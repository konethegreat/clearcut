// Written by Kone Tshivhinda & Claude
//! `Idempotency-Key` middleware for mutating REST endpoints (P1-05).

use crate::auth::{ApiProblem, AppState, Authed};
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use clearcut_store::{IdempotencyBegin, Store, StoredIdempotentResponse, TenantId, DEFAULT_IDEMPOTENCY_TTL};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
pub const IDEMPOTENCY_REPLAYED_HEADER: &str = "idempotency-replayed";
const MAX_KEY_LEN: usize = 255;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024 + 1024;

pub type IdempotencyFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, clearcut_store::Error>> + Send + 'a>>;

/// Persistence backend for `Idempotency-Key` records. The real implementation is [`Store`];
/// unit tests use an in-memory fake.
pub trait IdempotencyStore: Send + Sync + 'static {
    fn begin<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        ttl: Duration,
    ) -> IdempotencyFuture<'a, IdempotencyBegin>;

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredIdempotentResponse,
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
        ttl: Duration,
    ) -> IdempotencyFuture<'a, IdempotencyBegin> {
        Box::pin(self.begin_idempotency(tenant, key, request_hash, ttl))
    }

    fn complete<'a>(
        &'a self,
        tenant: TenantId,
        key: &'a str,
        request_hash: [u8; 32],
        response: StoredIdempotentResponse,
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

fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn extract_key(headers: &axum::http::HeaderMap) -> Result<Option<String>, ()> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let Ok(text) = first.to_str() else {
        return Err(());
    };
    if text.is_empty() || text.len() > MAX_KEY_LEN || !text.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(());
    }
    Ok(Some(text.to_string()))
}

fn fingerprint(method: &Method, path_and_query: &str, body: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(method.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(path_and_query.as_bytes());
    hasher.update([0]);
    hasher.update(body);
    hasher.finalize().into()
}

fn bad_key() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid Idempotency-Key header" })),
    )
        .into_response()
}

fn conflict(message: &str) -> Response {
    (StatusCode::CONFLICT, Json(json!({ "error": message }))).into_response()
}

fn replay_response(stored: StoredIdempotentResponse) -> Response {
    let status = StatusCode::from_u16(stored.status_code).unwrap_or(StatusCode::OK);
    let mut builder = Response::builder().status(status).header(
        HeaderName::from_static(IDEMPOTENCY_REPLAYED_HEADER),
        HeaderValue::from_static("true"),
    );
    if let Some(content_type) = stored.content_type {
        if let Ok(value) = HeaderValue::from_str(&content_type) {
            builder = builder.header(CONTENT_TYPE, value);
        }
    }
    builder
        .body(Body::from(stored.body))
        .unwrap_or_else(|_| ApiProblem::Internal.into_response())
}

struct AbortOnDrop {
    store: Option<Arc<dyn IdempotencyStore>>,
    tenant: TenantId,
    key: String,
    request_hash: [u8; 32],
}

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.store = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            let tenant = self.tenant;
            let key = std::mem::take(&mut self.key);
            let hash = self.request_hash;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = store.abort(tenant, &key, hash).await;
                });
            }
        }
    }
}

pub(crate) async fn idempotency_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if !is_mutating(request.method()) || !request.headers().contains_key(IDEMPOTENCY_KEY_HEADER) {
        return next.run(request).await;
    }
    let Some(store_arc) = state.idempotency_arc() else {
        return next.run(request).await;
    };

    let (mut parts, body) = request.into_parts();
    let authed = match Authed::from_request_parts(&mut parts, &state).await {
        Ok(authed) => authed,
        Err(problem) => return problem.into_response(),
    };
    parts.extensions.insert(authed.clone());

    let key = match extract_key(&parts.headers) {
        Ok(Some(key)) => key,
        Ok(None) => {
            let req = Request::from_parts(parts, body);
            return next.run(req).await;
        }
        Err(()) => return bad_key(),
    };

    let body_bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "request body too large" })),
            )
                .into_response();
        }
    };

    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let request_hash = fingerprint(&parts.method, path_and_query, &body_bytes);
    let tenant = TenantId(authed.principal().tenant());

    match store_arc
        .begin(tenant, &key, request_hash, DEFAULT_IDEMPOTENCY_TTL)
        .await
    {
        Ok(IdempotencyBegin::Proceed) => {}
        Ok(IdempotencyBegin::Replay(stored)) => return replay_response(stored),
        Ok(IdempotencyBegin::Conflict) => {
            return conflict("idempotency key already used with a different request");
        }
        Ok(IdempotencyBegin::InProgress) => {
            return conflict("a request with this idempotency key is already in progress");
        }
        Err(error) => {
            tracing::error!(%error, "idempotency check failed");
            return ApiProblem::Internal.into_response();
        }
    }

    let mut drop_guard = AbortOnDrop {
        store: Some(store_arc.clone()),
        tenant,
        key: key.clone(),
        request_hash,
    };

    let req = Request::from_parts(parts, Body::from(body_bytes));
    let response = next.run(req).await;
    let (resp_parts, resp_body) = response.into_parts();
    let resp_bytes = match axum::body::to_bytes(resp_body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%error, "failed to buffer response for idempotency");
            drop_guard.disarm();
            let _ = store_arc.abort(tenant, &key, request_hash).await;
            return ApiProblem::Internal.into_response();
        }
    };

    if resp_parts.status.is_server_error() {
        drop_guard.disarm();
        let _ = store_arc.abort(tenant, &key, request_hash).await;
    } else {
        let content_type = resp_parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let stored = StoredIdempotentResponse {
            status_code: resp_parts.status.as_u16(),
            content_type,
            body: resp_bytes.to_vec(),
        };
        drop_guard.disarm();
        if let Err(error) = store_arc.complete(tenant, &key, request_hash, stored).await {
            tracing::error!(%error, "failed to store idempotent response");
        }
    }

    Response::from_parts(resp_parts, Body::from(resp_bytes))
}

#[cfg(test)]
mod tests;
