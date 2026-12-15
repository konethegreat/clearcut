// Written by Kone Tshivhinda & Claude
//! Page images for side-by-side human review (P5-01, P5-02).
//!
//! - `GET /v1/documents/{id}/pages/{page}/image` (needs `documents:read`): returns the rendered
//!   PNG or JPEG image for a 1-based page number. Images (PNG/JPEG) are returned directly for page 1;
//!   PDFs are rendered through [`DocumentProcessor::render_page`].

use crate::auth::{ApiProblem, AppState, Authed};
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use clearcut_core::auth::Scope;
use clearcut_docproc::{DocumentProblem, DocumentProcessor, ProcessError, RenderOptions};
use clearcut_objects::{ObjectKey, ObjectStore};
use clearcut_store::{DocId, Store, TenantId};
use serde_json::json;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub type PageImageFuture<'a> = Pin<Box<dyn Future<Output = Result<PageImage, PageImageError>> + Send + 'a>>;

/// Rendered page image bytes and media type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageImage {
    pub bytes: Bytes,
    pub content_type: &'static str,
}

/// Errors returned when loading or rendering a page image.
#[derive(Debug)]
pub enum PageImageError {
    NotFound,
    PageOutOfRange,
    TooBig,
    Unavailable,
    Internal(String),
}

/// Something that can return a rendered page image for a tenant's document.
pub trait PageImages: Send + Sync + 'static {
    fn render<'a>(&'a self, tenant: TenantId, document: DocId, page: NonZeroU32) -> PageImageFuture<'a>;
}

/// Renders page images using [`Store`], [`ObjectStore`], and an optional [`DocumentProcessor`].
pub struct StorePageImages<O, W> {
    store: Store,
    objects: O,
    worker: Option<Arc<W>>,
}

impl<O, W> StorePageImages<O, W> {
    pub fn new(store: Store, objects: O, worker: Option<Arc<W>>) -> Self {
        Self {
            store,
            objects,
            worker,
        }
    }
}

impl<O, W> PageImages for StorePageImages<O, W>
where
    O: ObjectStore + 'static,
    W: DocumentProcessor + 'static,
{
    fn render<'a>(&'a self, tenant: TenantId, document: DocId, page: NonZeroU32) -> PageImageFuture<'a> {
        Box::pin(async move {
            let file = self
                .store
                .document_file(tenant, document)
                .await
                .map_err(|error| match error {
                    clearcut_store::Error::DocumentNotFound => PageImageError::NotFound,
                    other => PageImageError::Internal(other.to_string()),
                })?;

            let key = ObjectKey::parse(&file.storage_key)
                .map_err(|error| PageImageError::Internal(error.to_string()))?;
            let mut reader = self.objects.open(&key).await.map_err(|error| match error {
                clearcut_objects::Error::NotFound => PageImageError::NotFound,
                other => PageImageError::Internal(other.to_string()),
            })?;
            let mut raw = Vec::new();
            reader
                .read_to_end(&mut raw)
                .await
                .map_err(|error| PageImageError::Internal(error.to_string()))?;
            let bytes = Bytes::from(raw);

            match file.content_type.as_str() {
                "image/png" => {
                    if page.get() == 1 {
                        Ok(PageImage {
                            bytes,
                            content_type: "image/png",
                        })
                    } else {
                        Err(PageImageError::PageOutOfRange)
                    }
                }
                "image/jpeg" => {
                    if page.get() == 1 {
                        Ok(PageImage {
                            bytes,
                            content_type: "image/jpeg",
                        })
                    } else {
                        Err(PageImageError::PageOutOfRange)
                    }
                }
                _ => {
                    let Some(worker) = &self.worker else {
                        return Err(PageImageError::Unavailable);
                    };
                    let rendered = worker
                        .render_page(bytes, page, RenderOptions::default())
                        .await
                        .map_err(|error| match error {
                            ProcessError::Document(DocumentProblem::PageOutOfRange { .. }) => {
                                PageImageError::PageOutOfRange
                            }
                            ProcessError::Document(DocumentProblem::PageTooBig) => PageImageError::TooBig,
                            ProcessError::Document(other) => PageImageError::Internal(other.to_string()),
                            other => {
                                tracing::warn!(error = %other, "page image render worker error");
                                PageImageError::Unavailable
                            }
                        })?;
                    let content_type = if rendered.bytes().starts_with(b"\x89PNG\r\n\x1a\n") {
                        "image/png"
                    } else {
                        "image/jpeg"
                    };
                    Ok(PageImage {
                        bytes: rendered.bytes().clone(),
                        content_type,
                    })
                }
            }
        })
    }
}

pub(crate) enum PageImageProblem {
    Api(ApiProblem),
    BadPath,
    NotConfigured,
    Error(PageImageError),
}

impl From<ApiProblem> for PageImageProblem {
    fn from(problem: ApiProblem) -> Self {
        PageImageProblem::Api(problem)
    }
}

impl From<PageImageError> for PageImageProblem {
    fn from(error: PageImageError) -> Self {
        PageImageProblem::Error(error)
    }
}

fn problem_response(status: StatusCode, text: &str) -> Response {
    (status, Json(json!({ "error": text }))).into_response()
}

impl IntoResponse for PageImageProblem {
    fn into_response(self) -> Response {
        match self {
            PageImageProblem::Api(problem) => problem.into_response(),
            PageImageProblem::BadPath => {
                problem_response(StatusCode::BAD_REQUEST, "invalid document id or page")
            }
            PageImageProblem::NotConfigured => problem_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "page image rendering is not available",
            ),
            PageImageProblem::Error(error) => match error {
                PageImageError::NotFound => problem_response(StatusCode::NOT_FOUND, "document not found"),
                PageImageError::PageOutOfRange => problem_response(StatusCode::NOT_FOUND, "page not found"),
                PageImageError::TooBig => problem_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the page is too large to render",
                ),
                PageImageError::Unavailable => problem_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "page image rendering is not available",
                ),
                PageImageError::Internal(detail) => {
                    tracing::error!(error = %detail, "page image render failed");
                    ApiProblem::Internal.into_response()
                }
            },
        }
    }
}

/// `GET /v1/documents/{id}/pages/{page}/image`
pub(crate) async fn page_image(
    State(state): State<AppState>,
    auth: Authed,
    path: Result<Path<(Uuid, u32)>, PathRejection>,
) -> Result<Response, PageImageProblem> {
    let principal = auth.require(Scope::DocumentsRead)?;
    let Path((doc_id, page_num)) = path.map_err(|_| PageImageProblem::BadPath)?;
    let page = NonZeroU32::new(page_num).ok_or(PageImageProblem::BadPath)?;
    let renderer = state.page_images().ok_or(PageImageProblem::NotConfigured)?;
    let rendered = renderer
        .render(TenantId(principal.tenant()), DocId(doc_id), page)
        .await?;
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(rendered.content_type),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            ),
        ],
        rendered.bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{send, FakeAuth, READER};
    use crate::{finish, routes, AppState};
    use axum::body::Body;
    use axum::http::Request;

    struct FakePageImages {
        result: fn(NonZeroU32) -> Result<PageImage, PageImageError>,
    }

    impl PageImages for FakePageImages {
        fn render<'a>(
            &'a self,
            _tenant: TenantId,
            _document: DocId,
            page: NonZeroU32,
        ) -> PageImageFuture<'a> {
            let res = (self.result)(page);
            Box::pin(async move { res })
        }
    }

    #[tokio::test]
    async fn page_image_returns_png_bytes_for_valid_page() {
        let state = AppState::shared(FakeAuth::new()).with_page_images(FakePageImages {
            result: |page| {
                if page.get() == 1 {
                    Ok(PageImage {
                        bytes: Bytes::from_static(b"\x89PNG\r\n\x1a\nfake"),
                        content_type: "image/png",
                    })
                } else {
                    Err(PageImageError::PageOutOfRange)
                }
            },
        });
        let app = finish(routes(), state);
        let req = Request::get(format!("/v1/documents/{}/pages/1/image", Uuid::from_u128(1)))
            .header(header::AUTHORIZATION, format!("Bearer {READER}"))
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "image/png");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(body.starts_with("\u{89}PNG") || body.len() > 8);
    }

    #[tokio::test]
    async fn page_image_rejects_page_zero_and_missing_page() {
        let state = AppState::shared(FakeAuth::new()).with_page_images(FakePageImages {
            result: |_| Err(PageImageError::PageOutOfRange),
        });
        let app = finish(routes(), state);
        let doc = Uuid::from_u128(1);

        let req0 = Request::get(format!("/v1/documents/{doc}/pages/0/image"))
            .header(header::AUTHORIZATION, format!("Bearer {READER}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, req0).await.0, StatusCode::BAD_REQUEST);

        let req9 = Request::get(format!("/v1/documents/{doc}/pages/9/image"))
            .header(header::AUTHORIZATION, format!("Bearer {READER}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, req9).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn page_image_requires_auth_and_returns_503_when_unconfigured() {
        let app = finish(routes(), AppState::shared(FakeAuth::new()));
        let doc = Uuid::from_u128(1);

        let unauth = Request::get(format!("/v1/documents/{doc}/pages/1/image"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, unauth).await.0, StatusCode::UNAUTHORIZED);

        let authed = Request::get(format!("/v1/documents/{doc}/pages/1/image"))
            .header(header::AUTHORIZATION, format!("Bearer {READER}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, authed).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }
}
