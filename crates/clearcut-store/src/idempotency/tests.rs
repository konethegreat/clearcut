// Written by Kone Tshivhinda & Claude
use super::*;
use crate::tests::app_store;
use sqlx::PgPool;
use std::time::Duration;

fn hash(byte: u8) -> [u8; 32] {
    [byte; 32]
}

#[sqlx::test(migrations = "./migrations")]
async fn first_execution_replay_and_conflict(pool: PgPool) {
    let owner = Store::new(pool.clone());
    let tenant = owner.create_tenant("Acme").await.unwrap();
    let store = app_store(&pool).await;

    let start = store
        .begin_idempotency(tenant, "req-1", hash(1), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(start, IdempotencyStart::Proceed);

    // While in flight, same key + same hash returns InFlight; different hash returns Conflict.
    let in_flight = store
        .begin_idempotency(tenant, "req-1", hash(1), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(in_flight, IdempotencyStart::InFlight);

    let conflict_in_flight = store
        .begin_idempotency(tenant, "req-1", hash(2), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(conflict_in_flight, IdempotencyStart::Conflict);

    let expected = StoredResponse {
        status: 201,
        content_type: Some("application/json".to_string()),
        body: br#"{"document_id":"123"}"#.to_vec(),
    };
    store
        .complete_idempotency(tenant, "req-1", hash(1), &expected)
        .await
        .unwrap();

    let replay = store
        .begin_idempotency(tenant, "req-1", hash(1), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(replay, IdempotencyStart::Replay(expected));

    let conflict = store
        .begin_idempotency(tenant, "req-1", hash(2), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(conflict, IdempotencyStart::Conflict);
}

#[sqlx::test(migrations = "./migrations")]
async fn abort_allows_retry_and_tenants_are_isolated(pool: PgPool) {
    let owner = Store::new(pool.clone());
    let tenant_a = owner.create_tenant("Tenant A").await.unwrap();
    let tenant_b = owner.create_tenant("Tenant B").await.unwrap();
    let store = app_store(&pool).await;

    assert_eq!(
        store
            .begin_idempotency(tenant_a, "shared-key", hash(1), Duration::from_secs(60))
            .await
            .unwrap(),
        IdempotencyStart::Proceed
    );
    // Tenant B using the same key and different hash is completely independent.
    assert_eq!(
        store
            .begin_idempotency(tenant_b, "shared-key", hash(9), Duration::from_secs(60))
            .await
            .unwrap(),
        IdempotencyStart::Proceed
    );

    store
        .abort_idempotency(tenant_a, "shared-key", hash(1))
        .await
        .unwrap();

    assert_eq!(
        store
            .begin_idempotency(tenant_a, "shared-key", hash(1), Duration::from_secs(60))
            .await
            .unwrap(),
        IdempotencyStart::Proceed
    );
}

#[test]
fn rejects_invalid_keys_without_database() {
    assert!(valid_key("").is_err());
    assert!(valid_key("   ").is_err());
    assert!(valid_key("bad\nkey").is_err());
    assert!(valid_key(&"x".repeat(MAX_KEY_LEN + 1)).is_err());
    assert!(valid_key("valid-key_123").is_ok());
}
