// Written by Kone Tshivhinda & Claude
//! Idempotency-Key persistence for mutating REST endpoints (P1-05).

use crate::{Error, Result, Store, TenantId};
use std::time::Duration;

/// Default retention window for stored idempotency records (24 hours).
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum length of an `Idempotency-Key` header value.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 255;

/// A stored HTTP response for idempotent replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIdempotentResponse {
    pub status_code: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Outcome of claiming an `Idempotency-Key` for a tenant and request fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyBegin {
    /// No active record existed; the caller now owns the `in_progress` slot.
    Proceed,
    /// A completed record with the same request hash exists; replay its response.
    Replay(StoredIdempotentResponse),
    /// An active record exists with a different request hash.
    Conflict,
    /// Another request with the same key and request hash is still running.
    InProgress,
}

type ExistingRow = (Vec<u8>, String, Option<i16>, Option<String>, Option<Vec<u8>>);

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(Error::InvalidIdempotencyKey(
            "idempotency key must be 1 to 255 bytes",
        ));
    }
    Ok(())
}

impl Store {
    /// Attempts to claim `(tenant, key)` for `request_hash`.
    ///
    /// - If no unexpired row exists, inserts (or reclaims an expired) row in `in_progress` state
    ///   and returns [`IdempotencyBegin::Proceed`].
    /// - If an unexpired row exists with a different `request_hash`, returns [`IdempotencyBegin::Conflict`].
    /// - If an unexpired `in_progress` row exists with the same `request_hash`, returns [`IdempotencyBegin::InProgress`].
    /// - If an unexpired `completed` row exists with the same `request_hash`, returns [`IdempotencyBegin::Replay`].
    pub async fn begin_idempotency(
        &self,
        tenant: TenantId,
        key: &str,
        request_hash: [u8; 32],
        ttl: Duration,
    ) -> Result<IdempotencyBegin> {
        validate_key(key)?;
        let mut tx = self.begin(tenant).await?;
        let ttl_secs = ttl.as_secs_f64();

        let claimed: Option<String> = sqlx::query_scalar(
            "insert into idempotency_keys (tenant_id, idempotency_key, request_hash, state, expires_at) \
             values ($1, $2, $3, 'in_progress', now() + make_interval(secs => $4)) \
             on conflict (tenant_id, idempotency_key) do update \
                 set request_hash = excluded.request_hash, \
                     state = 'in_progress', \
                     status_code = null, \
                     content_type = null, \
                     response_body = null, \
                     created_at = now(), \
                     expires_at = excluded.expires_at \
             where idempotency_keys.expires_at <= now() \
             returning idempotency_key",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .bind(ttl_secs)
        .fetch_optional(&mut *tx)
        .await?;

        if claimed.is_some() {
            tx.commit().await?;
            return Ok(IdempotencyBegin::Proceed);
        }

        let existing: Option<ExistingRow> = sqlx::query_as(
            "select request_hash, state, status_code, content_type, response_body \
             from idempotency_keys \
             where tenant_id = $1 and idempotency_key = $2",
        )
        .bind(tenant.0)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;

        tx.commit().await?;

        let Some((stored_hash, state, status_code, content_type, response_body)) = existing else {
            // Concurrent delete/expiry between insert and select: let caller retry cleanly.
            return Ok(IdempotencyBegin::InProgress);
        };

        if stored_hash.as_slice() != request_hash.as_slice() {
            return Ok(IdempotencyBegin::Conflict);
        }

        match state.as_str() {
            "in_progress" => Ok(IdempotencyBegin::InProgress),
            "completed" => {
                let code = status_code.and_then(|c| u16::try_from(c).ok()).unwrap_or(500);
                Ok(IdempotencyBegin::Replay(StoredIdempotentResponse {
                    status_code: code,
                    content_type,
                    body: response_body.unwrap_or_default(),
                }))
            }
            _ => Ok(IdempotencyBegin::InProgress),
        }
    }

    /// Records the completed response for an `in_progress` idempotency slot.
    pub async fn complete_idempotency(
        &self,
        tenant: TenantId,
        key: &str,
        request_hash: [u8; 32],
        response: &StoredIdempotentResponse,
    ) -> Result<()> {
        validate_key(key)?;
        let status_code = i16::try_from(response.status_code)
            .map_err(|_| Error::InvalidIdempotencyKey("status code out of range"))?;
        let mut tx = self.begin(tenant).await?;
        sqlx::query(
            "update idempotency_keys \
             set state = 'completed', \
                 status_code = $4, \
                 content_type = $5, \
                 response_body = $6 \
             where tenant_id = $1 \
               and idempotency_key = $2 \
               and request_hash = $3 \
               and state = 'in_progress'",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .bind(status_code)
        .bind(response.content_type.as_deref())
        .bind(response.body.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Releases an `in_progress` idempotency slot (for example after a 5xx server failure)
    /// so the client may retry safely with the same key.
    pub async fn abort_idempotency(&self, tenant: TenantId, key: &str, request_hash: [u8; 32]) -> Result<()> {
        validate_key(key)?;
        let mut tx = self.begin(tenant).await?;
        sqlx::query(
            "delete from idempotency_keys \
             where tenant_id = $1 \
               and idempotency_key = $2 \
               and request_hash = $3 \
               and state = 'in_progress'",
        )
        .bind(tenant.0)
        .bind(key)
        .bind(request_hash.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Deletes expired idempotency records for `tenant`.
    pub async fn purge_expired_idempotency_keys(&self, tenant: TenantId) -> Result<u64> {
        let mut tx = self.begin(tenant).await?;
        let result = sqlx::query("delete from idempotency_keys where tenant_id = $1 and expires_at <= now()")
            .bind(tenant.0)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests;
