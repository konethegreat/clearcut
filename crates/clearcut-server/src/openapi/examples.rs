// Written by Kone Tshivhinda & Claude
//! Validates every golden fixture in `contracts/examples/` against `contracts/openapi.json`.

use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use uuid::Uuid;

const EXAMPLES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/examples");
const OPENAPI_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/openapi.json");

#[derive(Debug, Deserialize)]
pub(super) struct Fixture {
    pub(super) description: String,
    pub(super) method: String,
    pub(super) path: String,
    #[serde(default)]
    pub(super) path_params: BTreeMap<String, Value>,
    #[serde(default)]
    pub(super) query: BTreeMap<String, Value>,
    pub(super) request: Option<FixtureRequest>,
    pub(super) response: FixtureResponse,
}

#[derive(Debug, Deserialize)]
pub(super) struct FixtureRequest {
    pub(super) content_type: String,
    pub(super) body: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FixtureResponse {
    pub(super) status: u16,
    pub(super) content_type: Option<String>,
    pub(super) body: Option<Value>,
}

pub(super) fn load_openapi() -> Value {
    let raw = std::fs::read_to_string(OPENAPI_FILE).expect("read contracts/openapi.json");
    serde_json::from_str(&raw).expect("parse contracts/openapi.json")
}

pub(super) fn load_fixtures() -> Vec<(String, Fixture)> {
    let dir = Path::new(EXAMPLES_DIR);
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read contracts/examples directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    entries.sort();
    assert!(
        !entries.is_empty(),
        "contracts/examples/ must contain at least one .json fixture"
    );
    entries
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let fixture: Fixture = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
            assert!(
                !fixture.description.trim().is_empty(),
                "{name}: description must not be empty"
            );
            (name, fixture)
        })
        .collect()
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> &'a Value {
    let target = reference
        .strip_prefix("#/")
        .unwrap_or_else(|| panic!("only local $ref supported, got {reference}"));
    target
        .split('/')
        .try_fold(root, |node, key| node.get(key))
        .unwrap_or_else(|| panic!("unresolvable $ref: {reference}"))
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("unsupported JSON Schema type: {other}"),
    }
}

fn is_valid_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let year: Option<u32> = s[0..4].parse().ok();
    let month: Option<u32> = s[5..7].parse().ok();
    let day: Option<u32> = s[8..10].parse().ok();
    match (year, month, day) {
        (Some(_), Some(m), Some(d)) => (1..=12).contains(&m) && (1..=31).contains(&d),
        _ => false,
    }
}

fn validate_schema(value: &Value, schema: &Value, root: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        if schema.as_bool() == Some(false) {
            return Err(format!("{path}: schema is `false`"));
        }
        return Ok(());
    };

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        let target = resolve_ref(root, reference);
        return validate_schema(value, target, root, path);
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for (i, sub) in all_of.iter().enumerate() {
            validate_schema(value, sub, root, &format!("{path}.allOf[{i}]"))?;
        }
    }

    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let mut errors = Vec::new();
        let mut matched = false;
        for sub in any_of {
            match validate_schema(value, sub, root, path) {
                Ok(()) => {
                    matched = true;
                    break;
                }
                Err(e) => errors.push(e),
            }
        }
        if !matched {
            return Err(format!(
                "{path}: value did not match anyOf ({})",
                errors.join("; ")
            ));
        }
    }

    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let mut matches = 0usize;
        let mut errors = Vec::new();
        for sub in one_of {
            match validate_schema(value, sub, root, path) {
                Ok(()) => matches += 1,
                Err(e) => errors.push(e),
            }
        }
        if matches != 1 {
            return Err(format!(
                "{path}: expected exactly 1 oneOf match, got {matches} ({})",
                errors.join("; ")
            ));
        }
    }

    if let Some(type_val) = obj.get("type") {
        let ok = match type_val {
            Value::String(t) => matches_type(value, t),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| matches_type(value, t)),
            _ => false,
        };
        if !ok {
            return Err(format!("{path}: expected type {type_val}, got {value}"));
        }
    }

    if let Some(expected) = obj.get("const") {
        if value != expected {
            return Err(format!("{path}: expected const {expected}, got {value}"));
        }
    }

    if let Some(variants) = obj.get("enum").and_then(Value::as_array) {
        if !variants.iter().any(|v| v == value) {
            return Err(format!("{path}: value {value} is not in enum {variants:?}"));
        }
    }

    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
            if (len as u64) < min {
                return Err(format!("{path}: string shorter than minLength {min}"));
            }
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
            if (len as u64) > max {
                return Err(format!("{path}: string longer than maxLength {max}"));
            }
        }
        if let Some(format) = obj.get("format").and_then(Value::as_str) {
            match format {
                "uuid" if Uuid::parse_str(s).is_err() => {
                    return Err(format!("{path}: invalid uuid `{s}`"));
                }
                "date" if !is_valid_date(s) => {
                    return Err(format!("{path}: invalid date `{s}`"));
                }
                _ => {}
            }
        }
    }

    if let Some(n) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
            if n < min {
                return Err(format!("{path}: {n} < minimum {min}"));
            }
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
            if n > max {
                return Err(format!("{path}: {n} > maximum {max}"));
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_items {
                return Err(format!("{path}: array exceeds maxItems {max_items}"));
            }
        }
        if let Some(item_schema) = obj.get("items") {
            for (i, item) in arr.iter().enumerate() {
                validate_schema(item, item_schema, root, &format!("{path}[{i}]"))?;
            }
        }
    }

    if let Some(map) = value.as_object() {
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            for req in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(req) {
                    return Err(format!("{path}: missing required property `{req}`"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        let additional = obj.get("additionalProperties");
        for (key, val) in map {
            if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
                validate_schema(val, prop_schema, root, &format!("{path}.{key}"))?;
            } else if let Some(add) = additional {
                if add.as_bool() == Some(false) {
                    return Err(format!("{path}: unexpected property `{key}`"));
                }
                if add.is_object() {
                    validate_schema(val, add, root, &format!("{path}.{key}"))?;
                }
            }
        }
    }

    Ok(())
}

fn validate_parameters(name: &str, fixture: &Fixture, operation: &Value, root: &Value) {
    let params = operation
        .get("parameters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for param in &params {
        let param_name = param["name"].as_str().unwrap_or("");
        let location = param["in"].as_str().unwrap_or("");
        let required = param["required"].as_bool().unwrap_or(false);
        let schema = &param["schema"];

        match location {
            "path" => {
                let value = fixture.path_params.get(param_name);
                if required && value.is_none() {
                    panic!("{name}: missing required path_params.{param_name}");
                }
                if let Some(val) = value {
                    validate_schema(val, schema, root, &format!("{name}:path_params.{param_name}"))
                        .unwrap_or_else(|e| panic!("{e}"));
                }
            }
            "query" => {
                let value = fixture.query.get(param_name);
                if required && value.is_none() {
                    panic!("{name}: missing required query.{param_name}");
                }
                if let Some(val) = value {
                    validate_schema(val, schema, root, &format!("{name}:query.{param_name}"))
                        .unwrap_or_else(|e| panic!("{e}"));
                }
            }
            _ => {}
        }
    }

    let declared_query: BTreeSet<&str> = params
        .iter()
        .filter(|p| p["in"].as_str() == Some("query"))
        .filter_map(|p| p["name"].as_str())
        .collect();
    for key in fixture.query.keys() {
        assert!(
            declared_query.contains(key.as_str()),
            "{name}: query parameter `{key}` is not documented in OpenAPI"
        );
    }
}

pub(super) fn validate_all_examples() {
    let openapi = load_openapi();
    let fixtures = load_fixtures();
    let paths = openapi["paths"]
        .as_object()
        .expect("openapi.paths must be an object");

    let mut covered: BTreeSet<(String, String)> = BTreeSet::new();

    for (name, fixture) in &fixtures {
        let method = fixture.method.to_lowercase();
        let path_item = paths
            .get(&fixture.path)
            .unwrap_or_else(|| panic!("{name}: path `{}` not in contracts/openapi.json", fixture.path));
        let operation = path_item.get(&method).unwrap_or_else(|| {
            panic!(
                "{name}: {} {} not in contracts/openapi.json",
                fixture.method, fixture.path
            )
        });
        covered.insert((method.clone(), fixture.path.clone()));

        validate_parameters(name, fixture, operation, &openapi);

        if let Some(req_body) = operation.get("requestBody") {
            let required = req_body["required"].as_bool().unwrap_or(false);
            let req = fixture.request.as_ref().unwrap_or_else(|| {
                if required {
                    panic!("{name}: operation requires requestBody, but fixture has no `request`");
                }
                panic!("{name}: fixture missing `request` for operation with requestBody");
            });
            let content = req_body["content"]
                .as_object()
                .expect("requestBody.content must be an object");
            let media = content.get(&req.content_type).unwrap_or_else(|| {
                panic!(
                    "{name}: request content_type `{}` not in OpenAPI requestBody.content",
                    req.content_type
                )
            });
            if req.content_type == "application/json" {
                let body = req
                    .body
                    .as_ref()
                    .unwrap_or_else(|| panic!("{name}: JSON request must include `body`"));
                if let Some(schema) = media.get("schema") {
                    validate_schema(body, schema, &openapi, &format!("{name}:request.body"))
                        .unwrap_or_else(|e| panic!("{e}"));
                }
            }
        } else if let Some(req) = &fixture.request {
            assert!(
                req.body.is_none(),
                "{name}: operation has no requestBody, but fixture has request.body"
            );
        }

        let status_key = fixture.response.status.to_string();
        let resp_spec = operation["responses"].get(&status_key).unwrap_or_else(|| {
            panic!(
                "{name}: response status {status_key} not documented for {} {}",
                fixture.method, fixture.path
            )
        });

        if let Some(content) = resp_spec.get("content").and_then(Value::as_object) {
            let ct =
                fixture.response.content_type.as_deref().unwrap_or_else(|| {
                    panic!("{name}: response.content_type required for status {status_key}")
                });
            let media = content.get(ct).unwrap_or_else(|| {
                panic!("{name}: response content_type `{ct}` not documented for status {status_key}")
            });
            if ct == "application/json" {
                let body = fixture
                    .response
                    .body
                    .as_ref()
                    .unwrap_or_else(|| panic!("{name}: JSON response must include `body`"));
                if let Some(schema) = media.get("schema") {
                    validate_schema(body, schema, &openapi, &format!("{name}:response.body"))
                        .unwrap_or_else(|e| panic!("{e}"));
                }
            }
        } else {
            assert!(
                fixture.response.body.is_none(),
                "{name}: response status {status_key} has no content in OpenAPI, but fixture has response.body"
            );
        }
    }

    for (path, methods) in paths {
        for method in methods.as_object().unwrap().keys() {
            assert!(
                covered.contains(&(method.clone(), path.clone())),
                "OpenAPI operation {} {} has no golden fixture in contracts/examples/",
                method.to_uppercase(),
                path
            );
        }
    }
}
