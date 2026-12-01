// Written by Kone Tshivhinda & Claude
use super::*;
use crate::tests::new_document;
use sqlx::PgPool;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

async fn app_store(pool: &PgPool) -> Store {
    let options = pool.connect_options().as_ref().clone().username("clearcut_app");
    let app_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap();
    Store::new(app_pool)
}

#[sqlx::test]
async fn erase_records_orphan_and_cleanup_clears_it_on_success(pool: PgPool) {
    let tenant = Store::new(pool.clone()).create_tenant("Acme").await.unwrap();
    let store = app_store(&pool).await;
    let doc = new_document(1);
    let key = doc.storage_key.clone();
    let added = store.add_document(tenant, &doc).await.unwrap();

    store.erase_document(tenant, added.id).await.unwrap();

    let pending = store.pending_orphan_objects(100).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tenant, tenant);
    assert_eq!(pending[0].storage_key, key);
    assert_eq!(pending[0].attempts, 0);

    let outcome = store
        .cleanup_orphan_object(tenant, &key, || async { Ok::<(), std::io::Error>(()) })
        .await
        .unwrap();
    assert_eq!(outcome, OrphanCleanupOutcome::Deleted);
    assert!(store.pending_orphan_objects(100).await.unwrap().is_empty());
}

#[sqlx::test]
async fn failed_cleanup_increments_attempts_and_recovers_on_retry(pool: PgPool) {
    let tenant = Store::new(pool.clone()).create_tenant("Acme").await.unwrap();
    let store = app_store(&pool).await;
    let doc = new_document(2);
    let key = doc.storage_key.clone();
    let added = store.add_document(tenant, &doc).await.unwrap();
    store.erase_document(tenant, added.id).await.unwrap();

    let err = store
        .cleanup_orphan_object(tenant, &key, || async {
            Err::<(), _>(std::io::Error::other("disk busy"))
        })
        .await
        .unwrap_err();
    assert!(matches!(err, OrphanCleanupError::Delete(_)));

    let pending = store.pending_orphan_objects(100).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attempts, 1);

    let outcome = store
        .cleanup_orphan_object(tenant, &key, || async { Ok::<(), std::io::Error>(()) })
        .await
        .unwrap();
    assert_eq!(outcome, OrphanCleanupOutcome::Deleted);
    assert!(store.pending_orphan_objects(100).await.unwrap().is_empty());
}

#[sqlx::test]
async fn cleanup_keeps_file_and_clears_orphan_when_re_uploaded(pool: PgPool) {
    let tenant = Store::new(pool.clone()).create_tenant("Acme").await.unwrap();
    let store = app_store(&pool).await;
    let doc = new_document(3);
    let key = doc.storage_key.clone();
    let added = store.add_document(tenant, &doc).await.unwrap();
    store.erase_document(tenant, added.id).await.unwrap();

    // Identical bytes re-uploaded before the orphan sweep runs.
    store.add_document(tenant, &doc).await.unwrap();
    assert!(store.pending_orphan_objects(100).await.unwrap().is_empty());

    let called = Arc::new(AtomicBool::new(false));
    let called_clone = Arc::clone(&called);
    let outcome = store
        .cleanup_orphan_object(tenant, &key, move || async move {
            called_clone.store(true, Ordering::SeqCst);
            Ok::<(), std::io::Error>(())
        })
        .await
        .unwrap();
    assert_eq!(outcome, OrphanCleanupOutcome::StillInUse);
    assert!(!called.load(Ordering::SeqCst));
}
