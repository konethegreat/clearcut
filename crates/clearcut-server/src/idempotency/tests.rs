// Written by Kone Tshivhinda & Claude
use super::*;
use crate::tests::{bearer, json, send, FakeAuth, READER, WRITER};
use crate::{finish, routes, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::Router;
use clearcut_core::auth::Scope;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Clone)]
enum Entry {
    InProgress {
        hash: [u8; 32],
    },
    Completed {
        hash: [u8; 32],
        response: StoredIdempotentResponse,
    },
}

#[derive(Default)]
struct FakeIdempotency {
    entries: Mutex<HashMap<(Uuid, String), Entry>>,
}

impl IdempotencyStore for FakeIdempotency {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        _ttl: Duration,
    ) -> IdempotencyFuture<'a, IdempotencyBegin> {
        Box::pin(async move {
            let mut map = self.entries.lock().unwrap();
            let k = (tenant.0, key.to_string());
            match map.get(&k) {
                None => {
                    map.insert(k, Entry::InProgress { hash: request_hash });
                    Ok(IdempotencyBegin::Proceed)
                }
                Some(Entry::InProgress { hash }) => {
                    if *hash == request_hash {
                        Ok(IdempotencyBegin::InProgress)
                    } else {
                        Ok(IdempotencyBegin::Conflict)
                    }
                }
                Some(Entry::Completed { hash, response }) => {
                    if *hash == request_hash {
                        Ok(IdempotencyBegin::Replay(response.clone()))
                    } else {
                        Ok(IdempotencyBegin::Conflict)
                    }
                }
            }
        })
    }

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredIdempotentResponse,
    ) -> IdempotencyFuture<'a, ()> {
        Box::pin(async move {
            let mut map = self.entries.lock().unwrap();
            let k = (tenant.0, key.to_string());
            if matches!(map.get(&k), Some(Entry::InProgress { hash }) if *hash == request_hash) {
                map.insert(
                    k,
                    Entry::Completed {
                        hash: request_hash,
                        response,
                    },
                );
            }
            Ok(())
        })
    }

    fn abort<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, ()> {
        Box::pin(async move {
            let mut map = self.entries.lock().unwrap();
            let k = (tenant.0, key.to_string());
            if matches!(map.get(&k), Some(Entry::InProgress { hash }) if *hash == request_hash) {
                map.remove(&k);
            }
            Ok(())
        })
    }
}

fn test_app(
    calls: Arc<AtomicUsize>,
    fail_next: Arc<AtomicUsize>,
    idem: Arc<FakeIdempotency>,
) -> (Router, Arc<FakeAuth>) {
    let fake_auth = FakeAuth::new();
    let calls_post = calls.clone();
    let fail_post = fail_next.clone();
    let calls_del = calls.clone();
    let app_routes = routes()
        .route(
            "/test/mutate",
            post(move |auth: Authed, body: String| {
                let calls = calls_post.clone();
                let fail = fail_post.clone();
                async move {
                    auth.require(Scope::DocumentsWrite)?;
                    let count = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if fail.load(Ordering::SeqCst) > 0 {
                        fail.fetch_sub(1, Ordering::SeqCst);
                        return Ok::<_, ApiProblem>((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "transient" })),
                        ));
                    }
                    Ok::<_, ApiProblem>((StatusCode::CREATED, Json(json!({ "count": count, "echo": body }))))
                }
            }),
        )
        .route(
            "/test/mutate/{id}",
            delete(move |auth: Authed| {
                let calls = calls_del.clone();
                async move {
                    auth.require(Scope::DocumentsWrite)?;
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ApiProblem>(StatusCode::NO_CONTENT)
                }
            }),
        )
        .route(
            "/test/read-only",
            get(|_auth: Authed, State(_): State<AppState>| async { "ok" }),
        );
    let state = AppState::shared(fake_auth.clone())
        .with_idempotency(IdempotencyArc(idem))
        .with_rate_limit(NonZeroU32::new(10).unwrap());
    (finish(app_routes, state), fake_auth)
}

struct IdempotencyArc(Arc<FakeIdempotency>);

impl IdempotencyStore for IdempotencyArc {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        ttl: Duration,
    ) -> IdempotencyFuture<'a, IdempotencyBegin> {
        self.0.begin(tenant, key, request_hash, ttl)
    }

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredIdempotentResponse,
    ) -> IdempotencyFuture<'a, ()> {
        self.0.complete(tenant, key, request_hash, response)
    }

    fn abort<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, ()> {
        self.0.abort(tenant, key, request_hash)
    }
}

#[tokio::test]
async fn first_request_executes_and_second_matching_request_replays() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let idem = Arc::new(FakeIdempotency::default());
    let (app, _auth) = test_app(calls.clone(), fail_next, idem);

    let req1 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-1")
        .body(Body::from(r#"{"amount":100}"#))
        .unwrap();
    let (status1, headers1, body1) = send(&app, req1).await;
    assert_eq!(status1, StatusCode::CREATED);
    assert!(headers1.get(IDEMPOTENCY_REPLAYED_HEADER).is_none());
    assert_eq!(json(&body1)["count"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let req2 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-1")
        .body(Body::from(r#"{"amount":100}"#))
        .unwrap();
    let (status2, headers2, body2) = send(&app, req2).await;
    assert_eq!(status2, StatusCode::CREATED);
    assert_eq!(headers2.get(IDEMPOTENCY_REPLAYED_HEADER).unwrap(), "true");
    assert_eq!(body2, body1);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "handler must not run twice");
}

#[tokio::test]
async fn reusing_key_with_different_payload_or_path_returns_conflict() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let idem = Arc::new(FakeIdempotency::default());
    let (app, _) = test_app(calls.clone(), fail_next, idem);

    let req1 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-conflict")
        .body(Body::from(r#"{"amount":100}"#))
        .unwrap();
    let (status1, ..) = send(&app, req1).await;
    assert_eq!(status1, StatusCode::CREATED);

    // Different body with same key -> 409 Conflict
    let req2 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-conflict")
        .body(Body::from(r#"{"amount":200}"#))
        .unwrap();
    let (status2, _, body2) = send(&app, req2).await;
    assert_eq!(status2, StatusCode::CONFLICT);
    assert_eq!(
        json(&body2)["error"],
        "idempotency key already used with a different request"
    );

    // Different method/path with same key -> 409 Conflict
    let req3 = Request::delete("/test/mutate/123")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-conflict")
        .body(Body::empty())
        .unwrap();
    let (status3, ..) = send(&app, req3).await;
    assert_eq!(status3, StatusCode::CONFLICT);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn server_error_aborts_slot_so_retry_executes_again() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(1));
    let idem = Arc::new(FakeIdempotency::default());
    let (app, _) = test_app(calls.clone(), fail_next, idem);

    let req1 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-5xx")
        .body(Body::from("payload"))
        .unwrap();
    let (status1, ..) = send(&app, req1).await;
    assert_eq!(status1, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let req2 = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "req-5xx")
        .body(Body::from("payload"))
        .unwrap();
    let (status2, headers2, body2) = send(&app, req2).await;
    assert_eq!(status2, StatusCode::CREATED);
    assert!(headers2.get(IDEMPOTENCY_REPLAYED_HEADER).is_none());
    assert_eq!(json(&body2)["count"], 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn in_progress_key_returns_conflict() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let idem = Arc::new(FakeIdempotency::default());
    let hash = fingerprint(&Method::POST, "/test/mutate", b"payload");
    idem.entries.lock().unwrap().insert(
        (Uuid::from_u128(crate::tests::TENANT), "busy-key".to_string()),
        Entry::InProgress { hash },
    );
    let (app, _) = test_app(calls.clone(), fail_next, idem);

    let req = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "busy-key")
        .body(Body::from("payload"))
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        json(&body)["error"],
        "a request with this idempotency key is already in progress"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_key_is_400_and_unauthenticated_is_401_first() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let idem = Arc::new(FakeIdempotency::default());
    let (app, _) = test_app(calls.clone(), fail_next, idem);

    let unauth = Request::post("/test/mutate")
        .header(IDEMPOTENCY_KEY_HEADER, "")
        .body(Body::empty())
        .unwrap();
    let (status, ..) = send(&app, unauth).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let blank = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app, blank).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&body)["error"], "invalid Idempotency-Key header");

    let too_long = Request::post("/test/mutate")
        .header(header::AUTHORIZATION, bearer(WRITER))
        .header(IDEMPOTENCY_KEY_HEADER, "x".repeat(MAX_KEY_LEN + 1))
        .body(Body::empty())
        .unwrap();
    let (status, ..) = send(&app, too_long).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_requests_ignore_idempotency_key() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let idem = Arc::new(FakeIdempotency::default());
    let (app, _) = test_app(calls, fail_next, idem);

    let req = Request::get("/test/read-only")
        .header(header::AUTHORIZATION, bearer(READER))
        .header(IDEMPOTENCY_KEY_HEADER, "")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(IDEMPOTENCY_REPLAYED_HEADER).is_none());
    assert_eq!(body, "ok");
}
