// Written by Kone Tshivhinda & Claude
//! The orphan-file sweep: removes storage objects left behind by failed or
//! interrupted deletions once no document row references them.

use clearcut_intake::Intake;
use clearcut_objects::ObjectStore;
use clearcut_store::{OrphanCleanupOutcome, Store};
use std::time::Duration;
use tokio::sync::watch::Receiver;
use tokio::task::JoinHandle;

const BATCH: u16 = 100;
const FIRST_PASS: Duration = Duration::from_secs(30);
const BETWEEN_PASSES: Duration = Duration::from_secs(60 * 5);

/// Starts the orphan-file sweep, which runs until the server stops.
pub(crate) fn start<O: ObjectStore + 'static>(
    intake: Intake<O>,
    store: Store,
    mut stopped: Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if wait(FIRST_PASS, &mut stopped).await {
            return;
        }
        loop {
            sweep(&intake, &store).await;
            if wait(BETWEEN_PASSES, &mut stopped).await {
                return;
            }
        }
    })
}

async fn wait(duration: Duration, stopped: &mut Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = stopped.wait_for(|stopped| *stopped) => true,
    }
}

/// One pass over pending orphan objects across every tenant.
pub(crate) async fn sweep<O: ObjectStore>(intake: &Intake<O>, store: &Store) {
    let mut deleted = 0u64;
    let mut kept = 0u64;
    let mut failed = 0u64;
    loop {
        let candidates = match store.pending_orphan_objects(BATCH).await {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::error!(%error, "the orphan-file sweep could not list pending objects");
                break;
            }
        };
        let full_batch = candidates.len() == usize::from(BATCH);
        let mut progressed = 0u64;
        for orphan in candidates {
            match intake.sweep_orphan(orphan.tenant, &orphan.storage_key).await {
                Ok(OrphanCleanupOutcome::Deleted) => {
                    deleted += 1;
                    progressed += 1;
                }
                Ok(OrphanCleanupOutcome::StillInUse) => {
                    kept += 1;
                    progressed += 1;
                }
                Err(error) => {
                    failed += 1;
                    tracing::warn!(
                        %error,
                        tenant = %orphan.tenant.0,
                        storage_key = %orphan.storage_key,
                        attempts = orphan.attempts + 1,
                        "the orphan-file sweep could not delete an object"
                    );
                }
            }
        }
        if !full_batch || progressed == 0 {
            break;
        }
    }
    if deleted > 0 || kept > 0 || failed > 0 {
        tracing::info!(deleted, kept, failed, "orphan-file sweep finished");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clearcut_core::auth::{Principal, Scope};
    use clearcut_intake::{Limits, Upload};
    use clearcut_objects::{LocalDisk, ObjectKey, ObjectStore};
    use sqlx::PgPool;
    use uuid::Uuid;

    const PDF: &[u8] = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\ntrailer\n%%EOF";

    async fn app_store(pool: &PgPool) -> Store {
        let options = pool.connect_options().as_ref().clone().username("clearcut_app");
        let app_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        Store::new(app_pool)
    }

    #[sqlx::test(migrator = "clearcut_store::MIGRATOR")]
    async fn sweep_deletes_orphan_files_left_after_erasure(pool: PgPool) {
        let tenant = Store::new(pool.clone()).create_tenant("Acme").await.unwrap();
        let store = app_store(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        let disk = LocalDisk::new(dir.path());
        let intake = Intake::new(
            store.clone(),
            disk.clone(),
            Limits {
                max_upload_bytes: 1_000_000,
                tenant_quota_bytes: u64::MAX,
            },
        );
        let by = Principal::new(tenant.0, Uuid::from_u128(1), [Scope::DocumentsWrite]);
        let uploaded = intake
            .upload(
                &by,
                Upload {
                    filename: Some("a.pdf".into()),
                    content_type: "application/pdf".into(),
                    declared_length: Some(PDF.len() as u64),
                    body: PDF,
                },
            )
            .await
            .unwrap();
        let file = store.document_file(tenant, uploaded.document).await.unwrap();
        // Erase only in the database to simulate a crash before file deletion.
        store.erase_document(tenant, uploaded.document).await.unwrap();
        let key = ObjectKey::parse(&file.storage_key).unwrap();
        assert!(disk.exists(&key).await.unwrap());

        sweep(&intake, &store).await;

        assert!(!disk.exists(&key).await.unwrap());
        assert!(store.pending_orphan_objects(100).await.unwrap().is_empty());
    }
}
