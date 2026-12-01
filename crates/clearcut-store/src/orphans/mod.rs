// Written by Kone Tshivhinda & Claude
//! Orphan-object tracking for failed or interrupted file deletions.

use crate::{Error, Result, Store, TenantId};
use std::future::Future;
use uuid::Uuid;

/// Maximum error message length stored in `orphan_objects.last_error`.
const MAX_ERROR_BYTES: usize = 512;

/// A storage object left behind by an erased document or a failed deletion,
/// waiting to be removed once no document of the tenant references it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanObject {
    pub id: Uuid,
    pub tenant: TenantId,
    pub storage_key: String,
    pub attempts: i32,
}

/// Outcome of trying to clean up one orphan storage object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanCleanupOutcome {
    /// No document referenced the key, so the file was deleted and the row cleared.
    Deleted,
    /// A document of the tenant still references the key (re-upload), so the file was kept.
    StillInUse,
}

/// Failure from [`Store::cleanup_orphan_object`].
#[derive(Debug, thiserror::Error)]
pub enum OrphanCleanupError<E> {
    #[error("database error: {0}")]
    Database(#[from] Error),
    #[error("object delete error: {0}")]
    Delete(E),
}

fn truncate_error(error: &str) -> &str {
    if error.len() <= MAX_ERROR_BYTES {
        return error;
    }
    let mut end = MAX_ERROR_BYTES;
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    &error[..end]
}

impl Store {
    /// Lists orphan storage keys across every tenant that are no longer referenced
    /// by any document row, oldest first (up to `limit`, clamped to 1..=1000).
    pub async fn pending_orphan_objects(&self, limit: u16) -> Result<Vec<OrphanObject>> {
        let limit = i32::from(limit.clamp(1, 1000));
        let rows: Vec<(Uuid, Uuid, String, i32)> =
            sqlx::query_as("select id, tenant_id, storage_key, attempts from pending_orphan_objects($1)")
                .bind(limit)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, tenant, storage_key, attempts)| OrphanObject {
                id,
                tenant: TenantId(tenant),
                storage_key,
                attempts,
            })
            .collect())
    }

    /// Records a failed deletion (for example when a quota-refused upload could not
    /// remove its temporary object) so the orphan sweep will retry it later.
    pub async fn mark_orphan_object_failed(
        &self,
        tenant: TenantId,
        storage_key: &str,
        error: &str,
    ) -> Result<()> {
        let mut tx = self.begin(tenant).await?;
        sqlx::query(
            "insert into orphan_objects (tenant_id, storage_key, attempts, last_error) \
             values ($1, $2, 1, $3) \
             on conflict (tenant_id, storage_key) do update \
             set attempts = orphan_objects.attempts + 1, \
                 last_error = excluded.last_error",
        )
        .bind(tenant.0)
        .bind(storage_key)
        .bind(truncate_error(error))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Serializes against concurrent uploads for `tenant`, checks whether any
    /// document still references `storage_key`, and if not runs `delete_file`.
    ///
    /// If the key is still in use (for instance because the same bytes were
    /// re-uploaded), the file is kept and the orphan record is removed. If
    /// `delete_file` fails, `attempts` and `last_error` are updated so a later
    /// sweep can retry.
    pub async fn cleanup_orphan_object<F, Fut, E>(
        &self,
        tenant: TenantId,
        storage_key: &str,
        delete_file: F,
    ) -> std::result::Result<OrphanCleanupOutcome, OrphanCleanupError<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = std::result::Result<(), E>>,
        E: std::fmt::Display,
    {
        let mut tx = self.begin(tenant).await.map_err(OrphanCleanupError::Database)?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(tenant.0.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| OrphanCleanupError::Database(e.into()))?;

        let in_use: bool = sqlx::query_scalar(
            "select exists (select 1 from documents where tenant_id = $1 and storage_key = $2)",
        )
        .bind(tenant.0)
        .bind(storage_key)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| OrphanCleanupError::Database(e.into()))?;

        if in_use {
            sqlx::query("delete from orphan_objects where tenant_id = $1 and storage_key = $2")
                .bind(tenant.0)
                .bind(storage_key)
                .execute(&mut *tx)
                .await
                .map_err(|e| OrphanCleanupError::Database(e.into()))?;
            tx.commit()
                .await
                .map_err(|e| OrphanCleanupError::Database(e.into()))?;
            return Ok(OrphanCleanupOutcome::StillInUse);
        }

        match delete_file().await {
            Ok(()) => {
                sqlx::query("delete from orphan_objects where tenant_id = $1 and storage_key = $2")
                    .bind(tenant.0)
                    .bind(storage_key)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| OrphanCleanupError::Database(e.into()))?;
                tx.commit()
                    .await
                    .map_err(|e| OrphanCleanupError::Database(e.into()))?;
                Ok(OrphanCleanupOutcome::Deleted)
            }
            Err(err) => {
                let msg = err.to_string();
                sqlx::query(
                    "insert into orphan_objects (tenant_id, storage_key, attempts, last_error) \
                     values ($1, $2, 1, $3) \
                     on conflict (tenant_id, storage_key) do update \
                     set attempts = orphan_objects.attempts + 1, \
                         last_error = excluded.last_error",
                )
                .bind(tenant.0)
                .bind(storage_key)
                .bind(truncate_error(&msg))
                .execute(&mut *tx)
                .await
                .map_err(|e| OrphanCleanupError::Database(e.into()))?;
                tx.commit()
                    .await
                    .map_err(|e| OrphanCleanupError::Database(e.into()))?;
                Err(OrphanCleanupError::Delete(err))
            }
        }
    }
}

#[cfg(test)]
mod tests;
