// Written by Kone Tshivhinda & Claude
//! Idempotency-Key persistence (P1-05): prevents duplicate mutations when a
//! client retries a mutating REST request with the same `Idempotency-Key`.

use crate::{Error, Result, Store, TenantId};
use std::time::Duration;

/// Default time-to-live for stored idempotency records (24 hours).
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum byte length of an `Idempotency-Key` header value.
pub const MAX_KEY_LEN: usize = 255;

/// A stored HTTP response for an idempotent replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Outcome of starting an idempotent operation for `(tenant, key, request_hash)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyStart {
    /// No active record existed; an in-flight placeholder has been recorded.
    /// The caller owns execution and must call [`Store::complete_idempotency`]
    /// or [`Store::abort_idempotency`].
    Proceed,
    /// A completed response for the same key and request fingerprint already exists.
    Replay(StoredResponse),
    /// The same key was already used with a different request fingerprint.
    Conflict,
    /// Another request with the same key and request fingerprint is currently in flight.
    InFlight,
}

type ExistingRow = (Vec<u8>, Option<i16>, Option<String>, Option<Vec<u8>>);

fn valid_key(key: &str) -> Result<()> {
    if key.trim().is_empty()
        || key.len() > MAX_KEY_LEN
        || !key.is_ascii()
        || key.bytes().any(|b| b.is_ascii_control())
    {
        return Err(Error::InvalidIdempotencyKey);
    }
    Ok(())
}

impl Store {
    /// Begins an idempotent operation for `tenant` and `key`, locking or
    /// inspecting any existing record under row-level security.
    pub async fn begin_idempotency(
        &self,
        tenant: TenantId,
        key: &str,
        request_hash: [u8; 32],
        ttl: Duration,
    ) -> Result<IdempotencyStart> {
        valid_key(key)?;
        let ttl_secs = i64::try_from(ttl.as_secs().max(1)).unwrap_or(86_400);
        let mut tx = self.begin(tenant).await?;

        // Evict an expired record for this key so it can be reused cleanly.
        sqlx::query(
            "delete from idempotency_keys
             where tenant_id = $1 and key = $2 and expires_at <= now()",
        )
        .bind(tenant.0)
        .bind(key)
        .execute(&mut *tx)
        .await?;

        let inserted: Option<String> = sqlx::query_scalar(
            "insert into idempotency_keys (tenant_id, key, request_hash, expires_at)
             values ($1, $2, $3, now() + ($4 * interval '1 second'))
             on conflict (tenant_id, key) do nothing
             returning key",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .bind(ttl_secs)
        .fetch_optional(&mut *tx)
        .await?;

        if inserted.is_some() {
            tx.commit().await?;
            return Ok(IdempotencyStart::Proceed);
        }

        let existing: Option<ExistingRow> = sqlx::query_as(
            "select request_hash, status_code, content_type, response_body
             from idempotency_keys
             where tenant_id = $1 and key = $2",
        )
        .bind(tenant.0)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        let Some((stored_hash, status_code, content_type, response_body)) = existing else {
            return Ok(IdempotencyStart::InFlight);
        };
        if stored_hash.as_slice() != request_hash.as_slice() {
            return Ok(IdempotencyStart::Conflict);
        }
        let Some(status) = status_code else {
            return Ok(IdempotencyStart::InFlight);
        };
        let status = u16::try_from(status).unwrap_or(500);
        Ok(IdempotencyStart::Replay(StoredResponse {
            status,
            content_type,
            body: response_body.unwrap_or_default(),
        }))
    }

    /// Saves the completed response for an in-flight idempotency record.
    pub async fn complete_idempotency(
        &self,
        tenant: TenantId,
        key: &str,
        request_hash: [u8; 32],
        response: &StoredResponse,
    ) -> Result<()> {
        valid_key(key)?;
        let status = i16::try_from(response.status).unwrap_or(500);
        let mut tx = self.begin(tenant).await?;
        sqlx::query(
            "update idempotency_keys
             set status_code = $4,
                 content_type = $5,
                 response_body = $6
             where tenant_id = $1
               and key = $2
               and request_hash = $3
               and status_code is null",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .bind(status)
        .bind(response.content_type.as_deref())
        .bind(response.body.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes an in-flight idempotency record when the handler failed with a
    /// transient 5xx error or was cancelled before producing a response.
    pub async fn abort_idempotency(&self, tenant: TenantId, key: &str, request_hash: [u8; 32]) -> Result<()> {
        valid_key(key)?;
        let mut tx = self.begin(tenant).await?;
        sqlx::query(
            "delete from idempotency_keys
             where tenant_id = $1
               and key = $2
               and request_hash = $3
               and status_code is null",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
