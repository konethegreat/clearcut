// Written by Kone Tshivhinda & Claude
//! The REST API described as an OpenAPI 3.1 document: `contracts/openapi.json` in the repository.
//!
//! It is **generated from this code** and a test fails when the checked-in file is stale, so it
//! cannot drift. The shapes of the core types (`Invoice`, `InvoiceTotals`, `PageReading`) come from
//! the types themselves through `schemars`; the route list below is written by hand, and a second
//! test sends a request to every documented route and fails if the server does not know it.
//!
//! To rewrite the file after changing the API:
//! `CLEARCUT_UPDATE_CONTRACTS=1 cargo test -p clearcut-server openapi`.
//!
//! The promise to callers (docs/integration/timelex.md): everything under `/v1/` only gains
//! optional fields; a breaking change is a new `/v2/` path.

use clearcut_core::reading::reading_schema;
use clearcut_core::{Invoice, InvoiceTotals};
use serde_json::{json, Value};

fn schema_of<T: schemars::JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
}

/// A reference to a reusable error body, repeated on every protected call.
fn problem(status: &str, text: &str) -> (String, Value) {
    (
        status.to_string(),
        json!({ "description": text, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } }),
    )
}

fn responses(ok: Value, others: &[(&str, &str)]) -> Value {
    let mut map = serde_json::Map::new();
    for (code, body) in ok.as_object().cloned().unwrap_or_default() {
        map.insert(code, body);
    }
    for (code, text) in others {
        let (code, mut body) = problem(code, text);
        if code == "429" {
            body["headers"] = json!({
                "Retry-After": {
                    "description": "How many seconds to wait before trying again",
                    "schema": { "type": "integer" }
                }
            });
            body["content"]["application/json"]["schema"] = json!({
                "type": "object",
                "properties": {
                    "error": { "type": "string" },
                    "retry_after_seconds": { "type": "integer" }
                }
            });
        }
        map.insert(code, body);
    }
    Value::Object(map)
}

fn ok_json(status: &str, description: &str, schema: Value) -> Value {
    json!({ status: { "description": description, "content": { "application/json": { "schema": schema } } } })
}

fn id_param() -> Value {
    json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "string", "format": "uuid" } })
}

fn idempotency_key_param() -> Value {
    json!({
        "name": "Idempotency-Key",
        "in": "header",
        "required": false,
        "description": "Optional key (1-255 printable ASCII characters) so retries replay the stored response; reusing a key with a different request returns 409",
        "schema": { "type": "string", "minLength": 1, "maxLength": 255 }
    })
}

/// One operation. `scope` is the scope the call needs (`None` for a call that needs only a valid key).
fn op(
    summary: &str,
    scope: Option<&str>,
    parameters: Vec<Value>,
    request: Option<Value>,
    responses: Value,
) -> Value {
    let mut operation = json!({ "summary": summary, "parameters": parameters, "responses": responses });
    if let Some(scope) = scope {
        operation["x-required-scope"] = json!(scope);
    }
    if let Some(request) = request {
        operation["requestBody"] = request;
    }
    operation
}

/// The whole document.
pub fn document() -> Value {
    let mut invoice = schema_of::<Invoice>();
    let totals = schema_of::<InvoiceTotals>();
    // The core types' own definitions are inlined as components so references resolve in one file.
    let mut schemas = serde_json::Map::new();
    for schema in [&mut invoice] {
        if let Some(defs) = schema.get("$defs").and_then(Value::as_object).cloned() {
            for (name, def) in defs {
                schemas.insert(name, def);
            }
        }
        if let Some(object) = schema.as_object_mut() {
            object.remove("$defs");
            object.remove("$schema");
        }
    }
    let mut totals = totals;
    if let Some(defs) = totals.get("$defs").and_then(Value::as_object).cloned() {
        for (name, def) in defs {
            schemas.insert(name, def);
        }
    }
    if let Some(object) = totals.as_object_mut() {
        object.remove("$defs");
        object.remove("$schema");
    }
    let mut reading = serde_json::to_value(reading_schema()).unwrap_or(Value::Null);
    if let Some(object) = reading.as_object_mut() {
        object.remove("$schema");
    }
    schemas.insert("Invoice".into(), invoice);
    schemas.insert("InvoiceTotals".into(), totals);
    schemas.insert("PageReading".into(), reading);
    schemas.insert(
        "Error".into(),
        json!({ "type": "object", "required": ["error"], "properties": { "error": { "type": "string" } } }),
    );
    schemas.insert(
        "Refusal".into(),
        json!({
            "description": "Why a page cannot be confirmed yet: fixed names and places, never text from the document.",
            "type": "object",
            "properties": {
                "currency_missing": { "type": "boolean" },
                "problems": { "type": "array", "items": { "type": "object", "properties": { "path": { "type": "string" }, "kind": { "type": "string" } } } },
                "findings": { "type": "array", "items": { "type": "object", "description": "A check that failed; has a `type` and, for some, amounts." } }
            }
        }),
    );
    schemas.insert(
        "Coverage".to_string(),
        json!({
            "description": "Document-level coverage evidence: counts and geometry only, never content.",
            "type": "object",
            "properties": {
                "pages_read": { "type": "integer", "minimum": 0 },
                "pages_needs_review": { "type": "integer", "minimum": 0 },
                "pages_banded": { "type": "integer", "minimum": 0 },
                "parts_planned": { "type": "integer", "minimum": 0 },
                "parts_read": { "type": "integer", "minimum": 0 },
                "parts_failed": { "type": "integer", "minimum": 0 },
                "pages_text_dropped": { "type": "integer", "minimum": 0 },
                "pages_seam_uncertain": { "type": "integer", "minimum": 0 },
                "repair_rounds": { "type": "integer", "minimum": 0 },
                "repair_outcome": { "type": ["string", "null"] }
            }
        }),
    );

    let doc = |id: &str| -> Vec<Value> {
        let _ = id;
        vec![id_param()]
    };
    let auth = [
        ("401", "No valid key (the answer is identical for every failure)"),
        ("403", "The key lacks the required scope"),
        (
            "429",
            "This account has used its requests for the minute; Retry-After says how long to wait",
        ),
    ];
    let with_auth = |extra: &[(&'static str, &'static str)]| -> Vec<(&'static str, &'static str)> {
        let mut all: Vec<(&str, &str)> = auth.to_vec();
        all.extend_from_slice(extra);
        all
    };

    let paths = json!({
        "/health": { "get": op("Is the server up (no key needed)", None, vec![], None,
            ok_json("200", "Up", json!({ "type": "object", "properties": { "status": { "type": "string" }, "version": { "type": "string" } } }))) },
        "/v1/whoami": { "get": op("Which tenant, key and scopes these credentials carry", None, vec![], None,
            responses(ok_json("200", "The caller", json!({ "type": "object", "properties": { "tenant": { "type": "string" }, "key_id": { "type": "string" }, "scopes": { "type": "array", "items": { "type": "string" } } } })), &auth)) },
        "/v1/documents": {
            "post": op("Upload one document (the request body is the file itself)", Some("documents:write"),
                vec![json!({ "name": "filename", "in": "query", "required": false, "schema": { "type": "string" } }), idempotency_key_param()],
                Some(json!({ "required": true, "content": {
                    "application/pdf": { "schema": { "type": "string", "format": "binary" } },
                    "image/png": { "schema": { "type": "string", "format": "binary" } },
                    "image/jpeg": { "schema": { "type": "string", "format": "binary" } } } })),
                responses(json!({
                    "201": { "description": "Stored and queued to be read", "content": { "application/json": { "schema": { "type": "object", "properties": { "document_id": { "type": "string" }, "job_id": { "type": ["string", "null"] }, "duplicate": { "type": "boolean" }, "sha256": { "type": "string" }, "byte_size": { "type": "integer" }, "filename": { "type": "string" }, "media_type": { "type": "string" } } } } } },
                    "200": { "description": "This tenant had uploaded exactly these bytes before; the existing document is returned", "content": { "application/json": { "schema": { "type": "object", "properties": { "document_id": { "type": "string" }, "job_id": { "type": ["string", "null"] }, "duplicate": { "type": "boolean" }, "sha256": { "type": "string" }, "byte_size": { "type": "integer" }, "filename": { "type": "string" }, "media_type": { "type": "string" } } } } } } }),
                    &with_auth(&[("409", "Idempotency-Key was already used with a different request or is still in progress"), ("413", "Over the size limit"), ("415", "Not a PDF, PNG or JPEG"), ("507", "Storing this file would overfill the account's storage quota")]))),
            "get": op("The tenant's most recent documents, newest first", Some("documents:read"), vec![], None,
                responses(ok_json("200", "A list", json!({ "type": "object", "properties": { "documents": { "type": "array", "items": { "type": "object" } } } })), &auth)),
        },
        "/v1/documents/{id}": {
            "get": op("A document's status, page count, file name, number of events and coverage", Some("documents:read"), doc("id"), None,
                responses(ok_json("200", "The document", json!({ "type": "object", "properties": { "id": { "type": "string" }, "status": { "type": "string", "enum": ["received", "processing", "needs_review", "done"] }, "page_count": { "type": ["integer", "null"] }, "original_filename": { "type": "string" }, "events": { "type": "integer" }, "coverage": { "$ref": "#/components/schemas/Coverage" } } })), &with_auth(&[("404", "No such document, or it belongs to another tenant")]))),
            "delete": op("Erase the document, everything read from it and its file for good (POPIA)", Some("documents:write"), vec![id_param(), idempotency_key_param()], None,
                responses(json!({ "204": { "description": "Gone" } }), &with_auth(&[("404", "No such document, or it belongs to another tenant"), ("409", "A job is running on it, or Idempotency-Key conflicted")]))),
        },
        "/v1/search": { "get": op("Where a name, number, description or term occurs in the account's documents; one row per matching event, newest document first", Some("documents:read"),
            vec![
                json!({ "name": "q", "in": "query", "required": true, "schema": { "type": "string", "minLength": 2, "maxLength": 100 } }),
                json!({ "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 } }),
            ], None,
            responses(ok_json("200", "The matches", json!({ "type": "object", "properties": { "query": { "type": "string" }, "matches": { "type": "array", "items": { "type": "object", "properties": { "document_id": { "type": "string" }, "status": { "type": "string" }, "page_count": { "type": ["integer", "null"] }, "original_filename": { "type": "string" }, "created_at": { "type": "string" }, "event_id": { "type": "string" }, "type": { "type": "string" }, "page": { "type": "integer" }, "excerpt": { "type": "string" } } } } } })),
                &with_auth(&[("400", "The query is too short or too long, or the limit is not 1 to 200")]))) },
        "/v1/register": { "post": op("The register for a period or a list of documents, as a file: Excel, a zipped CSV bundle, JSON, PDF, HTML, Markdown or plain text", Some("documents:read"), vec![],
            Some(json!({ "required": true, "content": { "application/json": { "schema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "format": "date", "description": "First day, included; give it with to" },
                    "to": { "type": "string", "format": "date", "description": "Last day, included; give it with from" },
                    "document_ids": { "type": "array", "items": { "type": "string" }, "maxItems": 500, "description": "Exactly these documents; wins over the period" },
                    "format": { "type": "string", "enum": ["json", "html", "md", "txt", "xlsx", "csv", "pdf"], "default": "xlsx" },
                    "only_ready": { "type": "boolean", "default": false, "description": "Leave out documents awaiting review, and say how many in the manifest" }
                } } } } })),
            responses(json!({ "200": { "description": "The file", "content": { "application/json": {}, "text/html": {}, "text/markdown": {}, "text/plain": {}, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": {}, "application/zip": {}, "application/pdf": {} } } }),
                &with_auth(&[("400", "The body is not a JSON object, an explicit empty document_ids is refused, the dates, the list or the format make no sense, the amounts are too large to add up, or the register is over 500 documents or 50 000 line items"), ("404", "A named document is not this account's"), ("503", "The server has no store")]))) },
        "/v1/documents/{id}/events": { "get": op("The events as stored: the source of truth", Some("documents:read"), doc("id"), None,
            responses(ok_json("200", "Events and a one-line-each table", json!({ "type": "object", "properties": { "events": { "type": "array", "items": { "type": "object" } }, "table": { "type": "array", "items": { "type": "object" } } } })), &with_auth(&[("404", "Not found")]))) },
        "/v1/documents/{id}/report": { "get": op("The cited narration; every sentence names the events it comes from", Some("documents:read"),
            vec![id_param(), json!({ "name": "mode", "in": "query", "schema": { "type": "string", "enum": ["summary", "timeline", "grouped"] } })], None,
            responses(ok_json("200", "A report", json!({ "type": "object" })), &with_auth(&[("400", "Unknown mode"), ("404", "Not found")]))) },
        "/v1/documents/{id}/export": { "get": op("The document as a file to download: the same events laid out as JSON, CSV, Markdown, HTML, plain text, Excel, Word or PDF", Some("documents:read"),
            vec![id_param(), json!({ "name": "format", "in": "query", "schema": { "type": "string", "enum": ["json", "csv", "md", "html", "txt", "xlsx", "docx", "pdf"] } })], None,
            responses(json!({ "200": { "description": "The file", "content": { "application/json": {}, "text/csv": {}, "text/markdown": {}, "text/html": {}, "text/plain": {}, "application/pdf": {}, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": {}, "application/vnd.openxmlformats-officedocument.wordprocessingml.document": {} } } }), &with_auth(&[("400", "Unknown format"), ("404", "Not found")]))) },
        "/v1/documents/{id}/jobs": { "get": op("What is happening to a document: its jobs, newest first", Some("documents:read"), doc("id"), None,
            responses(ok_json("200", "Jobs", json!({ "type": "object", "properties": { "jobs": { "type": "array", "items": { "type": "object" } } } })), &with_auth(&[("404", "Not found")]))) },
        "/v1/documents/{id}/review": { "get": op("The pages waiting for a person, each with the reason it stopped, coverage notes and the reader's best draft", Some("documents:read"), doc("id"), None,
            responses(ok_json("200", "Pages and coverage", json!({ "type": "object", "properties": { "pages": { "type": "array", "items": { "type": "object", "properties": { "page": { "type": "integer" }, "reason": { "type": "string" }, "problems": { "type": "array" }, "findings": { "type": "array" }, "notes": { "type": "array" }, "reading": { "oneOf": [{ "$ref": "#/components/schemas/PageReading" }, { "type": "null" }] } } } }, "coverage": { "$ref": "#/components/schemas/Coverage" } } })), &with_auth(&[("404", "Not found")]))) },
        "/v1/documents/{id}/pages/{page}/review": { "post": op("A person's reading of a page, checked by the same rules as a model's; if it passes the page is confirmed and the document finished with no model call", Some("documents:write"),
            vec![id_param(), json!({ "name": "page", "in": "path", "required": true, "schema": { "type": "integer", "minimum": 1 } }), idempotency_key_param()],
            Some(json!({ "required": true, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PageReading" } } } })),
            responses(ok_json("200", "Confirmed; the document is queued to be finished", json!({ "type": "object", "properties": { "job_id": { "type": "string" } } })),
                &with_auth(&[("400", "Not a complete reading"), ("404", "Not found"), ("409", "The page is not waiting for review, or the document is being worked on"), ("422", "Not good enough yet: see `refusal`")]))) },
        "/v1/documents/{id}/pages/{page}/image": { "get": op("The rendered PNG or JPEG image for a 1-based page number, for side-by-side citation review", Some("documents:read"),
            vec![id_param(), json!({ "name": "page", "in": "path", "required": true, "schema": { "type": "integer", "minimum": 1 } })], None,
            responses(json!({ "200": { "description": "The rendered page image", "content": { "image/png": {}, "image/jpeg": {} } } }),
                &with_auth(&[("400", "Invalid document id or page"), ("404", "Document or page not found"), ("422", "The page is too large to render"), ("503", "Page image rendering is not available")]))) },
        "/v1/jobs/{id}/cancel": { "post": op("Cancel a job (a running one is asked to stop)", Some("documents:write"), vec![id_param(), idempotency_key_param()], None,
            responses(json!({
                "200": { "description": "Cancelled, or already finished", "content": { "application/json": { "schema": { "type": "object", "properties": { "job": { "type": "object" } } } } } },
                "202": { "description": "Running; it has been asked to stop", "content": { "application/json": { "schema": { "type": "object", "properties": { "job": { "type": "object" } } } } } }
            }), &with_auth(&[("404", "Not found"), ("409", "Idempotency-Key was already used with a different request or is still in progress")]))) },
        "/v1/anthropic-key": {
            "get": op("Whether this tenant has its own Anthropic key (never the key), and whose key the next job would use", Some("keys:admin"), vec![], None,
                responses(ok_json("200", "Status", json!({ "type": "object", "properties": { "configured": { "type": "boolean" }, "last4": { "type": ["string", "null"] }, "set_at": { "type": ["string", "null"] }, "checked_at": { "type": ["string", "null"] }, "check_ok": { "type": ["boolean", "null"] }, "source": { "type": "string", "enum": ["tenant", "server", "none"] }, "mode": { "type": "string", "enum": ["shared", "tenant-only"] }, "tenant_keys_enabled": { "type": "boolean" } } })), &auth)),
            "put": op("Set the tenant's own Anthropic key: checked with Anthropic for free, then stored encrypted; never shown again", Some("keys:admin"), vec![idempotency_key_param()],
                Some(json!({ "required": true, "content": { "application/json": { "schema": { "type": "object", "required": ["key"], "properties": { "key": { "type": "string" } }, "additionalProperties": false } } } })),
                responses(ok_json("200", "Stored", json!({ "type": "object", "properties": { "last4": { "type": "string" }, "models": { "type": "array", "items": { "type": "string" } }, "checked_at": { "type": "string" } } })),
                    &with_auth(&[("400", "Not a JSON object with one text field called key"), ("409", "Idempotency-Key was already used with a different request or is still in progress"), ("422", "An admin key, a login token, or a key Anthropic does not accept"), ("502", "Anthropic could not be reached to check it; nothing was stored"), ("503", "The server has no master key, so tenant keys are off")]))),
            "delete": op("Remove the tenant's own Anthropic key", Some("keys:admin"), vec![idempotency_key_param()], None,
                responses(ok_json("200", "Whether there was one", json!({ "type": "object", "properties": { "removed": { "type": "boolean" } } })), &with_auth(&[("409", "Idempotency-Key was already used with a different request or is still in progress")]))),
        },
        "/v1/invoices/calculate": { "post": op("Net, VAT and gross of an invoice: pure arithmetic, nothing stored. VAT is taken per tax category on the category subtotal. A line may carry `line_total`, used as given.", None, vec![],
            Some(json!({ "required": true, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Invoice" } } } })),
            responses(ok_json("200", "Totals in integer minor units", json!({ "type": "object", "properties": { "totals": { "$ref": "#/components/schemas/InvoiceTotals" }, "required_document": { "type": "string" }, "display_gross": { "type": "string" } } })), &[("401", "No valid key"), ("422", "The invoice cannot be calculated (no lines, a bad quantity, mixed currencies)"), ("429", "This account has used its requests for the minute; Retry-After says how long to wait")])) },
    });

    // The core types were generated with their own `#/$defs/...` references; their definitions now
    // live under `components`, so the references must point there.
    let document = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "ClearCut API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Upload an invoice, have it read and checked, get cited events, narration and exports. Money is integer minor units (cents), quantities are thousandths. Everything under /v1/ only gains optional fields; a breaking change is a new /v2/ path. Generated from the code; do not edit by hand.",
            "license": { "name": "Apache-2.0", "identifier": "Apache-2.0" }
        },
        "servers": [{ "url": "http://127.0.0.1:8080", "description": "A ClearCut server on your own computer (the port is CLEARCUT_BIND)" }],
        "security": [{ "bearer": [] }],
        "paths": paths,
        "components": {
            "securitySchemes": { "bearer": { "type": "http", "scheme": "bearer", "description": "A ClearCut API key (ccut_...), never an Anthropic key. Created with clearcut-admin or by a key with keys:admin." } },
            "schemas": Value::Object(schemas)
        }
    });
    serde_json::from_str(&document.to_string().replace("#/$defs/", "#/components/schemas/"))
        .unwrap_or(document)
}

#[cfg(test)]
mod examples;
#[cfg(test)]
mod tests;
