# Changelog

## Unreleased

- Add the Apache-2.0 `LICENSE`, `CONTRIBUTING.md`, `SECURITY.md` and this changelog.
- Add a `.gitleaks.toml` that allow-lists only the fake key in the pushed commit `9c5ffc5`, and a `deny.toml` for `cargo deny check licenses`.
- Split the invented test key in `contract/fixtures/secrets/cases.json` and `secrets.rs` so the working tree has no gitleaks match.
- CI: `permissions: contents: read`; drop the unused placeholder-config step from the exeat-e2e job.
- README: Rust 1.88 or newer (was 1.85); links to the new docs.
- Replace the app icon in `assets/icon` with the all-navy, subtle-grain version (SVG, 1024 px PNG, `.icns` and iconset).

## 0.1.0 (not released)

What is on `main`:

- `planloop-contract`: JSON Schemas (`urn:planloop:schema:1:*`) and fixtures for the trace, plan, session summary and config, validators, a front matter parser and the key tripwire.
- `planloopd`: the daemon on a 0600 Unix socket (HTTP/1.1, JSON, SSE). Each message starts a run that adds a step to a Markdown plan, re-reads the plan before the model call, streams the reply, runs tools under the approval policy, appends to `trace.jsonl` and ticks the step. The SQLite index is derived and rebuilt on start.
- Local model aliases (Ollama, mlx_lm.server, LM Studio) with fallback.
- MCP tools over stdio, including Musterbook memory. Memory writes and appends always wait for approval.
- `exeat.run` for sandboxed coding work, gated by an empty-by-default project allow-list, with exeat approvals forwarded.
- Frontier models through exeat's egress (Anthropic through a Messages adapter, OpenAI and xAI through chat completions), tested against the real exeat code at a pinned commit.
- `planloop` CLI with `init`, `chat`, `cancel`, `approve`, `deny`, `models`, `tools`, `memory`, `paths` and `validate`.
