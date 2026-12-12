// Written by Kone Tshivhinda & Claude
//! `Idempotency-Key` middleware for mutating REST endpoints (P1-05).
//!
//! When a caller sends `Idempotency-Key` on a mutating route (`POST`, `PUT`,
//! `DELETE`, `PATCH`, excluding the read-only `/v1/register` and pure
//! `/v1/invoices/calculate`), the request is authenticated, its method, URI
//! and body are fingerprinted with SHA-256, and:
//!
//! - First execution: runs the handler, stores 2xx-4xx responses, and aborts
//!   on 5xx or cancellation so the caller can safely retry.
//! - Matching retry: replays the stored status, `Content-Type`, and body with
//!   `Idempotency-Replayed: true`.
//! - Key reused with a different method, path, query, or body: returns `409 Conflict`.
//! - Concurrent in-flight request with the same key and fingerprint: returns `409 Conflict`.

use crate::auth::{ApiProblem, AppState, Authed};
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use clearcut_store::idempotency::{DEFAULT_IDEMPOTENCY_TTL, MAX_KEY_LEN};
use clearcut_store::{IdempotencyStart, Store, StoredResponse, TenantId};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Header name for client-supplied idempotency keys.
pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// Header set on replayed responses.
const IDEMPOTENCY_REPLAYED_HEADER: &str = "idempotency-replayed";

/// Maximum request body buffered when `Idempotency-Key` is present (64 MiB + 1 KiB).
const MAX_IDEMPOTENT_BODY_BYTES: usize = 64 * 1024 * 1024 + 1024;

/// Maximum response body stored for replay (4 MiB).
const MAX_IDEMPOTENT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub type IdempotencyFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, clearcut_store::Error>> + Send + 'a>>;

/// Persistence abstraction for idempotency records. The real implementation is
/// [`clearcut_store::Store`]; tests use an in-memory double.
pub trait IdempotencyStore: Send + Sync + 'static {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, IdempotencyStart>;

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredResponse,
    ) -> IdempotencyFuture<'a, ()>;

    fn abort<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, ()>;
}

impl IdempotencyStore for Store {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, IdempotencyStart> {
        Box::pin(self.begin_idempotency(tenant, key, request_hash, DEFAULT_IDEMPOTENCY_TTL))
    }

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredResponse,
    ) -> IdempotencyFuture<'a, ()> {
        Box::pin(async move {
            self.complete_idempotency(tenant, key, request_hash, &response)
                .await
        })
    }

    fn abort<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
    ) -> IdempotencyFuture<'a, ()> {
        Box::pin(self.abort_idempotency(tenant, key, request_hash))
    }
}

fn is_mutating_route(method: &Method, path: &str) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) && path != "/v1/register"
        && path != "/v1/invoices/calculate"
}

enum HeaderCheck {
    Absent,
    Present(String),
    Invalid(&'static str),
}

fn extract_idempotency_key(headers: &HeaderMap) -> HeaderCheck {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(first) = values.next() else {
        return HeaderCheck::Absent;
    };
    if values.next().is_some() {
        return HeaderCheck::Invalid("multiple Idempotency-Key headers are not allowed");
    }
    let Ok(raw) = first.to_str() else {
        return HeaderCheck::Invalid(
            "Idempotency-Key must be a non-empty printable ASCII string of at most 255 characters",
        );
    };
    if raw.trim().is_empty()
        || raw.len() > MAX_KEY_LEN
        || !raw.is_ascii()
        || raw.bytes().any(|b| b.is_ascii_control())
    {
        return HeaderCheck::Invalid(
            "Idempotency-Key must be a non-empty printable ASCII string of at most 255 characters",
        );
    }
    HeaderCheck::Present(raw.to_string())
}

fn fingerprint_request(method: &Method, path_and_query: &str, body: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(method.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(path_and_query.as_bytes());
    hasher.update(b"\0");
    hasher.update(body);
    hasher.finalize().into()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn replay_response(stored: StoredResponse) -> Response {
    let status = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::builder().status(status);
    if let Some(ct) = stored.content_type {
        if let Ok(value) = HeaderValue::from_str(&ct) {
            response = response.header(header::CONTENT_TYPE, value);
        }
    }
    response = response.header(
        HeaderName::from_static(IDEMPOTENCY_REPLAYED_HEADER),
        HeaderValue::from_static("true"),
    );
    response
        .body(Body::from(stored.body))
        .unwrap_or_else(|_| ApiProblem::Internal.into_response())
}

struct AbortOnDrop {
    store: Arc<dyn IdempotencyStore>,
    tenant: TenantId,
    key: String,
    request_hash: [u8; 32],
    armed: bool,
}

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let store = Arc::clone(&self.store);
            let tenant = self.tenant;
            let key = std::mem::take(&mut self.key);
            let request_hash = self.request_hash;
            handle.spawn(async move {
                let _ = store.abort(tenant, &key, request_hash).await;
            });
        }
    }
}

/// Axum middleware enforcing `Idempotency-Key` semantics on mutating routes.
pub(crate) async fn idempotency_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !is_mutating_route(req.method(), req.uri().path()) {
        return next.run(req).await;
    }

    let key = match extract_idempotency_key(req.headers()) {
        HeaderCheck::Absent => return next.run(req).await,
        HeaderCheck::Invalid(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
        HeaderCheck::Present(key) => key,
    };

    let (mut parts, body) = req.into_parts();
    let authed = match Authed::from_request_parts(&mut parts, &state).await {
        Ok(authed) => authed,
        Err(problem) => return problem.into_response(),
    };
    let tenant = TenantId(authed.principal().tenant());
    parts.extensions.insert(authed.principal().clone());

    let Some(store) = state.idempotency_arc() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "idempotency store is not available",
        );
    };

    let body_bytes = match axum::body::to_bytes(body, MAX_IDEMPOTENT_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };

    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let request_hash = fingerprint_request(&parts.method, path_and_query, &body_bytes);

    match store.begin(tenant, &key, request_hash).await {
        Ok(IdempotencyStart::Proceed) => {}
        Ok(IdempotencyStart::Replay(stored)) => return replay_response(stored),
        Ok(IdempotencyStart::Conflict) => {
            return error_response(
                StatusCode::CONFLICT,
                "Idempotency-Key was already used with a different request",
            );
        }
        Ok(IdempotencyStart::InFlight) => {
            return error_response(
                StatusCode::CONFLICT,
                "a request with this Idempotency-Key is already in progress",
            );
        }
        Err(error) => {
            tracing::error!(%error, "idempotency check failed");
            return ApiProblem::Internal.into_response();
        }
    }

    let mut guard = AbortOnDrop {
        store: Arc::clone(&store),
        tenant,
        key: key.clone(),
        request_hash,
        armed: true,
    };

    let req = Request::from_parts(parts, Body::from(body_bytes));
    let response = next.run(req).await;
    let (resp_parts, resp_body) = response.into_parts();

    if resp_parts.status.is_server_error() {
        guard.disarm();
        if let Err(error) = store.abort(tenant, &key, request_hash).await {
            tracing::error!(%error, "failed to abort idempotency record after 5xx");
        }
        return Response::from_parts(resp_parts, resp_body);
    }

    let resp_bytes = match axum::body::to_bytes(resp_body, MAX_IDEMPOTENT_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%error, "failed to buffer idempotent response body");
            guard.disarm();
            let _ = store.abort(tenant, &key, request_hash).await;
            return ApiProblem::Internal.into_response();
        }
    };

    let content_type = resp_parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let stored = StoredResponse {
        status: resp_parts.status.as_u16(),
        content_type,
        body: resp_bytes.to_vec(),
    };
    if let Err(error) = store.complete(tenant, &key, request_hash, stored).await {
        tracing::error!(%error, "failed to save completed idempotency record");
    }
    guard.disarm();

    Response::from_parts(resp_parts, Body::from(resp_bytes))
}

#[cfg(test)]
mod tests;
