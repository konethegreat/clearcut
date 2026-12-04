// Written by Kone Tshivhinda & Claude
use super::*;
use crate::documents::{EraseFuture, Ingest, IngestFuture, UploadBody};
use crate::tests::{send, FakeAuth, READER, WRITER};
use crate::{app, AppState};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use clearcut_core::auth::Principal;
use clearcut_intake::{IntakeError, MediaType, Upload, Uploaded};
use clearcut_store::DocId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use uuid::Uuid;

type IdempotencyMap = HashMap<(Uuid, String), ([u8; 32], Option<StoredResponse>)>;

#[derive(Default)]
struct MemoryIdempotencyStore {
    records: Mutex<IdempotencyMap>,
}

impl IdempotencyStore for MemoryIdempotencyStore {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, IdempotencyStart> {
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let entry = (tenant.0, key.to_string());
            match records.get(&entry) {
                None => {
                    records.insert(entry, (request_hash, None));
                    Ok(IdempotencyStart::Proceed)
                }
                Some((existing_hash, _)) if *existing_hash != request_hash => Ok(IdempotencyStart::Conflict),
                Some((_, None)) => Ok(IdempotencyStart::InFlight),
                Some((_, Some(stored))) => Ok(IdempotencyStart::Replay(stored.clone())),
            }
        })
    }

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredResponse,
    ) -> IdempotencyFuture<'a, ()> {
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let entry = (tenant.0, key.to_string());
            if let Some((existing_hash, slot)) = records.get_mut(&entry) {
                if *existing_hash == request_hash && slot.is_none() {
                    *slot = Some(response);
                }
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
            let mut records = self.records.lock().unwrap();
            let entry = (tenant.0, key.to_string());
            if let Some((existing_hash, None)) = records.get(&entry) {
                if *existing_hash == request_hash {
                    records.remove(&entry);
                }
            }
            Ok(())
        })
    }
}

struct CountingIngest {
    calls: AtomicUsize,
    fail_with_io: Mutex<bool>,
}

impl CountingIngest {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail_with_io: Mutex::new(false),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Ingest for Arc<CountingIngest> {
    fn ingest<'a>(&'a self, _by: &'a Principal, upload: Upload<UploadBody>) -> IngestFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_with_io.lock().unwrap() {
                return Err(IntakeError::Storage(clearcut_objects::Error::Io(
                    std::io::Error::other("transient disk error"),
                )));
            }
            Ok(Uploaded {
                document: DocId(Uuid::from_u128(0xD0C)),
                job: Some(Uuid::from_u128(0x10B)),
                duplicate: false,
                sha256_hex: "aa".repeat(32),
                byte_size: 4,
                filename: upload.filename.unwrap_or_else(|| "invoice.pdf".into()),
                media_type: MediaType::Pdf,
            })
        })
    }

    fn erase<'a>(&'a self, _by: &'a Principal, _document: DocId) -> EraseFuture<'a> {
        Box::pin(async {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

fn test_app(ingest: Arc<CountingIngest>) -> axum::Router {
    let idempotency = Arc::new(MemoryIdempotencyStore::default());
    app(AppState::shared(FakeAuth::new())
        .with_ingest(ingest)
        .with_idempotency_arc(idempotency))
}

#[tokio::test]
async fn first_execution_replays_matching_request_and_rejects_conflict() {
    let ingest = CountingIngest::new();
    let router = test_app(Arc::clone(&ingest));

    let req1 = Request::builder()
        .method("POST")
        .uri("/v1/documents?filename=inv.pdf")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header(header::CONTENT_TYPE, "application/pdf")
        .header("Idempotency-Key", "upload-001")
        .body(Body::from(b"%PDF-1".to_vec()))
        .unwrap();
    let (status1, headers1, body1) = send(&router, req1).await;
    assert_eq!(status1, StatusCode::CREATED);
    assert!(headers1.get(IDEMPOTENCY_REPLAYED_HEADER).is_none());
    assert_eq!(ingest.count(), 1);

    // Retry with the exact same key, path, and payload: handler is NOT called again.
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/documents?filename=inv.pdf")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header(header::CONTENT_TYPE, "application/pdf")
        .header("Idempotency-Key", "upload-001")
        .body(Body::from(b"%PDF-1".to_vec()))
        .unwrap();
    let (status2, headers2, body2) = send(&router, req2).await;
    assert_eq!(status2, StatusCode::CREATED);
    assert_eq!(
        headers2
            .get(IDEMPOTENCY_REPLAYED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(body1, body2);
    assert_eq!(ingest.count(), 1);

    // Same key with a different payload returns 409 Conflict without calling handler.
    let req3 = Request::builder()
        .method("POST")
        .uri("/v1/documents?filename=inv.pdf")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header(header::CONTENT_TYPE, "application/pdf")
        .header("Idempotency-Key", "upload-001")
        .body(Body::from(b"%PDF-DIFFERENT".to_vec()))
        .unwrap();
    let (status3, _, body3) = send(&router, req3).await;
    assert_eq!(status3, StatusCode::CONFLICT);
    assert!(body3.contains("Idempotency-Key"));
    assert_eq!(ingest.count(), 1);
}

#[tokio::test]
async fn server_error_aborts_record_so_retry_succeeds() {
    let ingest = CountingIngest::new();
    *ingest.fail_with_io.lock().unwrap() = true;
    let router = test_app(Arc::clone(&ingest));

    let req1 = Request::builder()
        .method("POST")
        .uri("/v1/documents")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header(header::CONTENT_TYPE, "application/pdf")
        .header("Idempotency-Key", "retry-after-500")
        .body(Body::from(b"%PDF".to_vec()))
        .unwrap();
    let (status1, _, _) = send(&router, req1).await;
    assert_eq!(status1, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(ingest.count(), 1);

    // Recover and retry with the same key and payload.
    *ingest.fail_with_io.lock().unwrap() = false;
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/documents")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header(header::CONTENT_TYPE, "application/pdf")
        .header("Idempotency-Key", "retry-after-500")
        .body(Body::from(b"%PDF".to_vec()))
        .unwrap();
    let (status2, headers2, _) = send(&router, req2).await;
    assert_eq!(status2, StatusCode::CREATED);
    assert!(headers2.get(IDEMPOTENCY_REPLAYED_HEADER).is_none());
    assert_eq!(ingest.count(), 2);
}

#[tokio::test]
async fn rejects_invalid_or_duplicate_idempotency_key_headers() {
    let ingest = CountingIngest::new();
    let router = test_app(Arc::clone(&ingest));

    let empty = Request::builder()
        .method("DELETE")
        .uri("/v1/documents/00000000-0000-0000-0000-000000000d0c")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "   ")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = send(&router, empty).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let duplicate = Request::builder()
        .method("DELETE")
        .uri("/v1/documents/00000000-0000-0000-0000-000000000d0c")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "k1")
        .header("Idempotency-Key", "k2")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = send(&router, duplicate).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(ingest.count(), 0);
}

#[tokio::test]
async fn unauthenticated_request_returns_401_before_idempotency() {
    let ingest = CountingIngest::new();
    let router = test_app(Arc::clone(&ingest));

    let req = Request::builder()
        .method("POST")
        .uri("/v1/documents")
        .header("Idempotency-Key", "unauth-1")
        .body(Body::from(b"%PDF".to_vec()))
        .unwrap();
    let (status, _, _) = send(&router, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(ingest.count(), 0);

    // Same key from an authenticated reader (lacking documents:write) returns 403, not 409.
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/documents")
        .header(header::AUTHORIZATION, format!("Bearer {READER}"))
        .header("Idempotency-Key", "unauth-1")
        .body(Body::from(b"%PDF".to_vec()))
        .unwrap();
    let (status2, _, _) = send(&router, req2).await;
    assert_eq!(status2, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn delete_with_no_content_replays_204() {
    let ingest = CountingIngest::new();
    let router = test_app(Arc::clone(&ingest));

    let req1 = Request::builder()
        .method("DELETE")
        .uri("/v1/documents/00000000-0000-0000-0000-000000000d0c")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "del-1")
        .body(Body::empty())
        .unwrap();
    let (status1, _, _) = send(&router, req1).await;
    assert_eq!(status1, StatusCode::NO_CONTENT);
    assert_eq!(ingest.count(), 1);

    let req2 = Request::builder()
        .method("DELETE")
        .uri("/v1/documents/00000000-0000-0000-0000-000000000d0c")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "del-1")
        .body(Body::empty())
        .unwrap();
    let (status2, headers2, _) = send(&router, req2).await;
    assert_eq!(status2, StatusCode::NO_CONTENT);
    assert_eq!(
        headers2
            .get(IDEMPOTENCY_REPLAYED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(ingest.count(), 1);
}

#[tokio::test]
async fn in_flight_and_cross_endpoint_reuse_return_409() {
    let idempotency = Arc::new(MemoryIdempotencyStore::default());
    let ingest = CountingIngest::new();
    let router = app(AppState::shared(FakeAuth::new())
        .with_ingest(Arc::clone(&ingest))
        .with_idempotency_arc(Arc::clone(&idempotency) as Arc<dyn IdempotencyStore>));

    let tenant = TenantId(Uuid::from_u128(crate::tests::TENANT));
    let hash = fingerprint_request(&Method::POST, "/v1/documents", b"%PDF");
    assert_eq!(
        idempotency.begin(tenant, "inflight-1", hash).await.unwrap(),
        IdempotencyStart::Proceed
    );

    // Same key, method, path, and body while first request is still in flight -> 409.
    let req_inflight = Request::builder()
        .method("POST")
        .uri("/v1/documents")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "inflight-1")
        .body(Body::from(b"%PDF".to_vec()))
        .unwrap();
    let (status, _, body) = send(&router, req_inflight).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("in progress"));
    assert_eq!(ingest.count(), 0);

    // Same key on a different mutating endpoint -> 409.
    let req_other_path = Request::builder()
        .method("DELETE")
        .uri("/v1/documents/00000000-0000-0000-0000-000000000d0c")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "inflight-1")
        .body(Body::empty())
        .unwrap();
    let (status2, _, _) = send(&router, req_other_path).await;
    assert_eq!(status2, StatusCode::CONFLICT);
    assert_eq!(ingest.count(), 0);
}

#[tokio::test]
async fn non_mutating_routes_ignore_idempotency_key() {
    let ingest = CountingIngest::new();
    let router = test_app(ingest);

    let req = Request::builder()
        .method("GET")
        .uri("/v1/whoami")
        .header(header::AUTHORIZATION, format!("Bearer {WRITER}"))
        .header("Idempotency-Key", "   ")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK);
}
