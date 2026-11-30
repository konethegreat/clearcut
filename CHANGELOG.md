# Changelog
All notable changes follow [Keep a Changelog](https://keepachangelog.com/) and [SemVer](https://semver.org/).

## [Unreleased]
### Security
- Bump transitive `url` to 2.5.9 in `Cargo.lock` for RUSTSEC-2026-0592 (stack overflow in `Url::origin()` on nested `blob:` URLs), which had turned the `Audit` workflow red since 2026-11-20.

### Added
- `clearcut-core`: money, VAT, invoice totals, lifecycle state machine, SA tax-invoice thresholds.
- `clearcut-server`: REST `/health` and `/v1/invoices/calculate`.
- `clearcut-mcp`: stdio MCP server with 3 tools.
- `@clearcut/sdk`: typed TypeScript client.
- Research, architecture, phases and worklog docs.
