# docs

| File | What it is |
|---|---|
| [research/01-market-landscape.md](research/01-market-landscape.md) | Modern invoicing/AR market, competitors, gaps |
| [research/02-south-africa-compliance.md](research/02-south-africa-compliance.md) | SARS VAT invoice rules and e-invoicing mandate |
| [research/03-mcp-and-agentic.md](research/03-mcp-and-agentic.md) | MCP spec 2026-07-28, Rust SDK, agent safety |
| [research/05-ingestion-narration-export.md](research/05-ingestion-narration-export.md) | Reading uploaded invoices, events, narration, grouping, export |
| [research/04-differentiation.md](research/04-differentiation.md) | How ClearCut stands out |
| [research/06-anthropic-api.md](research/06-anthropic-api.md) | The Anthropic API as it applies to ClearCut: limits, caching, errors, prices, retention (read 22 Oct 2026) |
| [research/07-idp-pipeline-prompts.md](research/07-idp-pipeline-prompts.md) | Parsing/ingestion prompts kept for a later phase, and how they sit against what ClearCut already does |
| [gold-set/](gold-set/README.md) | How to build the gold set: workflow, labelling and anonymisation guides, consent template, checklists |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Components and data flow |
| [BYOK.md](BYOK.md) | Bring your own Anthropic key: make a safe key, give it to ClearCut, check it, what it costs |
| [adr/](adr/) | Architecture decision records (0006: Postgres schema v1; 0007: auth and row-level security; 0010: gold set and evaluation; 0011: bring your own Anthropic key; 0012: the Anthropic adapter; 0013: the model-facing reading shape; 0014: the context-pack builder; 0015: the try-it deployment; 0016: page text, page images and text quality; 0017: the document analysis stage; 0018: the model router and escalation ladder; 0019: tenant Anthropic keys; 0020: the MCP server as a REST client; 0021: automatic retention; 0022: carried balances across the pages of a long invoice; 0023: backing VAT out of amounts printed inclusive; 0024: dividing only the standard-rated lines of a mixed page; 0025: rmcp 3.10.0+ vs MCP 2026-07-28 stateless spec and Streamable HTTP) |
| [ADMIN.md](ADMIN.md) | Operator runbook: `clearcut-admin`, first-time tenant setup, leaked keys |
| [PHASES.md](PHASES.md) | Roadmap with tasks and status |
| [TASKS.md](TASKS.md) | Entry point linking to the active AgentOS working plan |
| [agentos/](agentos/PHASES.md) | Active AgentOS phases, task checklist, and PR report log |
| [WORKLOG.md](WORKLOG.md) | Running log of work |
