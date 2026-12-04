// Written by Kone Tshivhinda & Claude
use super::*;
use crate::tests::{app_store, new_tenant};
use sqlx::PgPool;

fn hash(byte: u8) -> [u8; 32] {
    [byte; 32]
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn first_execution_then_replay_returns_stored_response(pool: PgPool) {
    let tenant = new_tenant(&pool, "Acme").await.unwrap();
    let store = app_store(&pool).await;

    let first = store
        .begin_idempotency(tenant, "key-1", hash(1), DEFAULT_IDEMPOTENCY_TTL)
        .await
        .unwrap();
    assert_eq!(first, IdempotencyBegin::Proceed);

    let stored = StoredIdempotentResponse {
        status_code: 201,
        content_type: Some("application/json".to_string()),
        body: br#"{"id":"doc-1"}"#.to_vec(),
    };
    store
        .complete_idempotency(tenant, "key-1", hash(1), &stored)
        .await
        .unwrap();

    let second = store
        .begin_idempotency(tenant, "key-1", hash(1), DEFAULT_IDEMPOTENCY_TTL)
        .await
        .unwrap();
    assert_eq!(second, IdempotencyBegin::Replay(stored));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn reusing_key_with_different_hash_returns_conflict(pool: PgPool) {
    let tenant = new_tenant(&pool, "Acme").await.unwrap();
    let store = app_store(&pool).await;

    assert_eq!(
        store
            .begin_idempotency(tenant, "key-2", hash(1), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );
    store
        .complete_idempotency(
            tenant,
            "key-2",
            hash(1),
            &StoredIdempotentResponse {
                status_code: 200,
                content_type: None,
                body: Vec::new(),
            },
        )
        .await
        .unwrap();

    let conflict = store
        .begin_idempotency(tenant, "key-2", hash(2), DEFAULT_IDEMPOTENCY_TTL)
        .await
        .unwrap();
    assert_eq!(conflict, IdempotencyBegin::Conflict);
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn in_progress_key_returns_in_progress_until_aborted(pool: PgPool) {
    let tenant = new_tenant(&pool, "Acme").await.unwrap();
    let store = app_store(&pool).await;

    assert_eq!(
        store
            .begin_idempotency(tenant, "key-3", hash(7), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );
    assert_eq!(
        store
            .begin_idempotency(tenant, "key-3", hash(7), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::InProgress
    );
    assert_eq!(
        store
            .begin_idempotency(tenant, "key-3", hash(8), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Conflict
    );

    store.abort_idempotency(tenant, "key-3", hash(7)).await.unwrap();
    assert_eq!(
        store
            .begin_idempotency(tenant, "key-3", hash(8), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn expired_key_is_reclaimed_and_tenants_are_isolated(pool: PgPool) {
    let t1 = new_tenant(&pool, "Tenant One").await.unwrap();
    let t2 = new_tenant(&pool, "Tenant Two").await.unwrap();
    let store = app_store(&pool).await;

    assert_eq!(
        store
            .begin_idempotency(t1, "shared-key", hash(1), Duration::ZERO)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );
    assert_eq!(
        store
            .begin_idempotency(t2, "shared-key", hash(2), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );

    // Expired key on t1 can be reclaimed with a new request hash.
    assert_eq!(
        store
            .begin_idempotency(t1, "shared-key", hash(9), DEFAULT_IDEMPOTENCY_TTL)
            .await
            .unwrap(),
        IdempotencyBegin::Proceed
    );
}

#[test]
fn blank_or_overlong_keys_are_rejected() {
    assert!(validate_key("").is_err());
    let over = "a".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1);
    assert!(validate_key(&over).is_err());
    assert!(validate_key("valid-key-123").is_ok());
}
