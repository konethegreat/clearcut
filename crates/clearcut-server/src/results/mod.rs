// Written by Kone Tshivhinda & Claude
//! Reading a document back: its status, its events, the narrated report and the downloads.
//!
//! - `GET /v1/documents/{id}`: the document's status, page count and file name.
//! - `GET /v1/documents/{id}/events`: the events as stored (the source of truth).
//! - `GET /v1/documents/{id}/report?mode=summary|timeline|grouped`: the narration, every
//!   sentence with the ids of the events it cites (a number that is not in them cannot be in it).
//! - `GET /v1/documents/{id}/export?format=json|csv|md|html|txt|xlsx|docx|pdf`: the same, as a file to download.
//!
//! All need `documents:read`; all answer `404` for something that does not exist **or belongs to
//! another tenant**, `400` for an id or a mode that makes no sense, `503` without a store.
//! Everything is made from the stored events, nothing else (ADR-0004).

mod export;

use crate::auth::{ApiProblem, AppState, Authed};
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use clearcut_core::auth::Scope;
use clearcut_core::event::Event;
use clearcut_core::narration::report::{narrate, NarrationMode};
use clearcut_core::register::{RegisterInput, Selection};
use clearcut_export::{render, DocumentFacts, ExportInput, Format};
use clearcut_store::page_readings::Coverage;
use clearcut_store::{DocId, DocumentInfo, DocumentSummary, SearchHit, Store, TenantId};
use serde::Serialize;
use serde_json::json;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use uuid::Uuid;

pub type ResultsFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, clearcut_store::Error>> + Send + 'a>>;

/// What the HTTP layer needs to read a document back. The real one is the store; tests use a fake.
pub trait Results: Send + Sync + 'static {
    /// The tenant's most recent documents, newest first.
    fn list<'a>(&'a self, tenant: TenantId, limit: u32) -> ResultsFuture<'a, Vec<DocumentSummary>>;

    /// [`clearcut_store::Error::DocumentNotFound`] if the tenant has no such document.
    fn info<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, DocumentInfo>;

    /// Every event of the document, oldest first.
    fn events<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, Vec<Event>>;

    /// The account's current events whose text contains `query`, newest document first.
    fn search<'a>(
        &'a self,
        tenant: TenantId,
        query: &'a str,
        limit: u32,
    ) -> ResultsFuture<'a, Vec<SearchHit>>;

    /// The documents a selection names, with their current events and the pages waiting for a
    /// person, in the shape `clearcut_core::register::build` takes.
    fn register<'a>(
        &'a self,
        tenant: TenantId,
        selection: &'a Selection,
        only_ready: bool,
    ) -> ResultsFuture<'a, RegisterInput>;

    /// Document-level coverage evidence (counts and geometry only, never content).
    fn coverage<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, Coverage>;
}

impl Results for Store {
    fn list<'a>(&'a self, tenant: TenantId, limit: u32) -> ResultsFuture<'a, Vec<DocumentSummary>> {
        Box::pin(async move { self.list_documents(tenant, limit).await })
    }

    fn info<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, DocumentInfo> {
        Box::pin(async move { self.document_info(tenant, document).await })
    }

    fn events<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, Vec<Event>> {
        Box::pin(async move { self.load_events(tenant, document).await })
    }

    fn search<'a>(
        &'a self,
        tenant: TenantId,
        query: &'a str,
        limit: u32,
    ) -> ResultsFuture<'a, Vec<SearchHit>> {
        Box::pin(async move { self.search_events(tenant, query, limit).await })
    }

    fn register<'a>(
        &'a self,
        tenant: TenantId,
        selection: &'a Selection,
        only_ready: bool,
    ) -> ResultsFuture<'a, RegisterInput> {
        Box::pin(async move { self.register_sources(tenant, selection, only_ready).await })
    }

    fn coverage<'a>(&'a self, tenant: TenantId, document: DocId) -> ResultsFuture<'a, Coverage> {
        Box::pin(async move { self.document_coverage(tenant, document).await })
    }
}

// ---------------------------------------------------------------- problems ----

pub(crate) enum ResultsProblem {
    Api(ApiProblem),
    NotConfigured,
    BadId,
    BadChoice(&'static str),
    Store(Box<clearcut_store::Error>),
}

impl From<ApiProblem> for ResultsProblem {
    fn from(problem: ApiProblem) -> Self {
        ResultsProblem::Api(problem)
    }
}

impl From<clearcut_store::Error> for ResultsProblem {
    fn from(error: clearcut_store::Error) -> Self {
        ResultsProblem::Store(Box::new(error))
    }
}

fn message(status: StatusCode, text: &str) -> Response {
    (status, Json(json!({ "error": text }))).into_response()
}

impl IntoResponse for ResultsProblem {
    fn into_response(self) -> Response {
        match self {
            ResultsProblem::Api(problem) => problem.into_response(),
            ResultsProblem::BadId => message(StatusCode::BAD_REQUEST, "invalid id"),
            ResultsProblem::BadChoice(text) => message(StatusCode::BAD_REQUEST, text),
            ResultsProblem::NotConfigured => message(
                StatusCode::SERVICE_UNAVAILABLE,
                "reading documents is not available",
            ),
            ResultsProblem::Store(error) => match *error {
                clearcut_store::Error::DocumentNotFound => {
                    message(StatusCode::NOT_FOUND, "document not found")
                }
                clearcut_store::Error::InvalidSelectionId(id) => {
                    message(StatusCode::BAD_REQUEST, &format!("not a document id: {id}"))
                }
                other => {
                    tracing::error!(error = %other, "a document request failed");
                    ApiProblem::Internal.into_response()
                }
            },
        }
    }
}

// ---------------------------------------------------------------- handlers ----

type Id = Result<Path<Uuid>, PathRejection>;

async fn load(
    state: &AppState,
    auth: &Authed,
    id: Id,
) -> Result<(DocumentInfo, Vec<Event>, Uuid), ResultsProblem> {
    let principal = auth.require(Scope::DocumentsRead)?;
    let Path(id) = id.map_err(|_| ResultsProblem::BadId)?;
    let results = state.results().ok_or(ResultsProblem::NotConfigured)?;
    let tenant = TenantId(principal.tenant());
    let info = results.info(tenant, DocId(id)).await?;
    let events = results.events(tenant, DocId(id)).await?;
    Ok((info, events, id))
}

#[derive(Serialize)]
pub(crate) struct CoverageView {
    pages_read: u32,
    pages_needs_review: u32,
    pages_banded: u32,
    parts_planned: u32,
    parts_read: u32,
    parts_failed: u32,
    pages_text_dropped: u32,
    pages_seam_uncertain: u32,
    repair_rounds: u32,
    repair_outcome: Option<String>,
}

impl From<Coverage> for CoverageView {
    fn from(c: Coverage) -> Self {
        CoverageView {
            pages_read: c.pages_read,
            pages_needs_review: c.pages_needs_review,
            pages_banded: c.pages_banded,
            parts_planned: c.parts_planned,
            parts_read: c.parts_read,
            parts_failed: c.parts_failed,
            pages_text_dropped: c.pages_text_dropped,
            pages_seam_uncertain: c.pages_seam_uncertain,
            repair_rounds: c.repair_rounds,
            repair_outcome: c.repair_outcome,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DocumentView {
    id: String,
    status: &'static str,
    page_count: Option<i32>,
    original_filename: String,
    events: usize,
    coverage: CoverageView,
}

#[derive(Serialize)]
struct SummaryView {
    id: String,
    status: &'static str,
    page_count: Option<i32>,
    original_filename: String,
    created_at: String,
}

/// `GET /v1/documents`: the most recent documents, newest first.
pub(crate) async fn list_documents(
    State(state): State<AppState>,
    auth: Authed,
) -> Result<Json<serde_json::Value>, ResultsProblem> {
    let principal = auth.require(Scope::DocumentsRead)?;
    let results = state.results().ok_or(ResultsProblem::NotConfigured)?;
    let documents = results.list(TenantId(principal.tenant()), 100).await?;
    let documents: Vec<SummaryView> = documents
        .into_iter()
        .map(|d| SummaryView {
            id: d.id.0.to_string(),
            status: d.status.as_str(),
            page_count: d.page_count,
            original_filename: d.original_filename,
            created_at: d
                .created_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
        })
        .collect();
    Ok(Json(json!({ "documents": documents })))
}

/// `GET /v1/search?q=<text>&limit=<n>`: where a name (or a number, a description, a term) occurs
/// in the account's documents, one row per matching event, newest document first.
pub(crate) async fn search(
    State(state): State<AppState>,
    auth: Authed,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, ResultsProblem> {
    let principal = auth.require(Scope::DocumentsRead)?;
    let text = query.get("q").map_or("", String::as_str).trim();
    let length = text.chars().count();
    if length < 2 {
        return Err(ResultsProblem::BadChoice("q must be at least 2 characters"));
    }
    if length > 100 {
        return Err(ResultsProblem::BadChoice("q must be at most 100 characters"));
    }
    let limit = match query.get("limit") {
        None => 50,
        Some(value) => value
            .parse::<u32>()
            .map_err(|_| ResultsProblem::BadChoice("limit must be a whole number from 1 to 200"))?,
    };
    if !(1..=200).contains(&limit) {
        return Err(ResultsProblem::BadChoice(
            "limit must be a whole number from 1 to 200",
        ));
    }
    let results = state.results().ok_or(ResultsProblem::NotConfigured)?;
    let hits = results.search(TenantId(principal.tenant()), text, limit).await?;
    let matches: Vec<serde_json::Value> = hits
        .iter()
        .map(|hit| {
            json!({
                "document_id": hit.document.id.0.to_string(),
                "status": hit.document.status.as_str(),
                "page_count": hit.document.page_count,
                "original_filename": hit.document.original_filename,
                "created_at": hit
                    .document
                    .created_at
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default(),
                "event_id": hit.event.id().as_str(),
                "type": hit.event.event_type().as_str(),
                "page": hit.event.citation().page.get(),
                "excerpt": excerpt(&hit.event, text),
            })
        })
        .collect();
    Ok(Json(json!({ "query": text, "matches": matches })))
}

/// The text that matched, cut to a readable length. Falls back to the event's first text (or its
/// date) when the match was on a field this function does not pick out.
fn excerpt(event: &Event, needle: &str) -> String {
    let needle = needle.to_lowercase();
    let mut texts: Vec<String> = event
        .payload()
        .searchable_text()
        .into_iter()
        .map(str::to_string)
        .collect();
    if let Some(date) = event.date() {
        texts.push(date.to_string());
    }
    let chosen = texts
        .iter()
        .find(|text| text.to_lowercase().contains(&needle))
        .or_else(|| texts.first());
    chosen.map(|text| truncate(text, 200)).unwrap_or_default()
}

/// At most `max` characters, marked when something was cut.
fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

/// `GET /v1/documents/{id}`
pub(crate) async fn get_document(
    State(state): State<AppState>,
    auth: Authed,
    id: Id,
) -> Result<Json<DocumentView>, ResultsProblem> {
    let principal = auth.require(Scope::DocumentsRead)?;
    let Path(doc_id) = id.map_err(|_| ResultsProblem::BadId)?;
    let results = state.results().ok_or(ResultsProblem::NotConfigured)?;
    let tenant = TenantId(principal.tenant());
    let doc = DocId(doc_id);
    let info = results.info(tenant, doc).await?;
    let events = results.events(tenant, doc).await?;
    let coverage = results.coverage(tenant, doc).await?;
    Ok(Json(DocumentView {
        id: doc_id.to_string(),
        status: info.status.as_str(),
        page_count: info.page_count,
        original_filename: info.original_filename,
        events: events.len(),
        coverage: CoverageView::from(coverage),
    }))
}

/// `GET /v1/documents/{id}/events`
pub(crate) async fn get_events(
    State(state): State<AppState>,
    auth: Authed,
    id: Id,
) -> Result<Json<serde_json::Value>, ResultsProblem> {
    let (_, events, _) = load(&state, &auth, id).await?;
    // `events` is what is stored; `table` is the same events, one line each, with the sentence that
    // tells them (for showing in a table).
    Ok(Json(json!({ "events": events, "table": export::rows(&events) })))
}

fn mode_of(query: &HashMap<String, String>) -> Result<NarrationMode, ResultsProblem> {
    match query.get("mode").map(String::as_str) {
        None | Some("summary") => Ok(NarrationMode::Summary),
        Some("timeline") => Ok(NarrationMode::Timeline),
        Some("grouped") => Ok(NarrationMode::GroupedReport),
        Some(_) => Err(ResultsProblem::BadChoice(
            "mode must be summary, timeline or grouped",
        )),
    }
}

/// `GET /v1/documents/{id}/report`
pub(crate) async fn get_report(
    State(state): State<AppState>,
    auth: Authed,
    id: Id,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, ResultsProblem> {
    let mode = mode_of(&query)?;
    let (_, events, _) = load(&state, &auth, id).await?;
    Ok(Json(export::report_json(&narrate(&events, mode))))
}

/// `GET /v1/documents/{id}/export`: the document as a file, laid out from the same export model
/// whatever the format (`json`, `csv`, `md`, `html`, `txt`, `xlsx`, `docx` or `pdf`).
pub(crate) async fn export_document(
    State(state): State<AppState>,
    auth: Authed,
    id: Id,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ResultsProblem> {
    let format = Format::parse(query.get("format").map_or("json", String::as_str)).ok_or(
        ResultsProblem::BadChoice("format must be json, csv, md, html, txt, xlsx, docx or pdf"),
    )?;
    let (info, events, id) = load(&state, &auth, id).await?;
    let input = ExportInput {
        document: DocumentFacts {
            id: id.to_string(),
            filename: info.original_filename.clone(),
            status: info.status.as_str().to_string(),
            page_count: info.page_count.and_then(|n| u32::try_from(n).ok()),
        },
        events: &events,
    };
    let file = render(format, &input).map_err(|error| {
        tracing::error!(%error, "an export could not be made");
        ResultsProblem::Api(ApiProblem::Internal)
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, file.content_type.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"clearcut-{id}.{}\"", file.extension),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        file.bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests;
