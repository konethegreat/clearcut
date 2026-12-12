# Contract Examples

Golden request and response fixtures for the ClearCut REST API (`contracts/openapi.json`).

## Purpose

- Gives external integrators (such as TimeLex) concrete, machine-checked request and response payloads for every endpoint in `contracts/openapi.json`.
- Includes the TimeLex invoice calculation test pair (`invoices.calculate.computed.post.json` and `invoices.calculate.given-line-total.post.json`).
- Validated in CI and locally by `cargo test -p clearcut-server openapi`.

## Fixture Format

Each `.json` file in this directory represents one HTTP interaction:

- `description`: Human-readable summary of the scenario.
- `method`: HTTP method (`GET`, `POST`, `PUT`, `DELETE`).
- `path`: OpenAPI path template (for example `/v1/documents/{id}`).
- `path_params` (optional): Object mapping path parameter names to example values.
- `query` (optional): Object mapping query parameter names to example values.
- `request` (optional): Object with `content_type` and optional `body` (omitted or `null` for binary uploads).
- `response`: Object with `status`, optional `content_type`, and optional `body` (omitted or `null` for `204 No Content`).
