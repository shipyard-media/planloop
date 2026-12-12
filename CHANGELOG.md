# Changelog

All notable changes to planloop are recorded here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and planloop
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The date on a version is
added when it is tagged.

## [Unreleased]

### Added

- Plan loop (`tools.plan_steps`, on by default): a planning call writes the steps into the plan
  file, then planloopd works through them one at a time with a short checklist, nudges a model
  that announces instead of calling a tool, retries transient tool errors (writes only when
  nothing was done: a structured `status: 429` or an `errno` of EBUSY/EAGAIN, never
  error text), and, when an http tool answers a call aimed at the step's own target with a
  structured 3xx/410 and a clean path to the same resource (only an `api` or `v2` prefix may
  differ), appends the new address to the step, keeping its original text. Tool output never
  ticks a step and read output never becomes an instruction. A redirect path may not contain
  `:` or `@`. A write to another host than the step's or the redirected call's does not count,
  paths match case-sensitively, and a redirect does not move a step that already has its write.
  A step longer than 1000 characters is cut with a visible marker and a trace note.
- Evidence-backed step completion (`evidence.rs`). Calls are classified as reads or writes
  (http by tool name or an HTTP-verb `method` next to a url; fs by name; SQL parsed from the
  statement; a tool's readOnlyHint is honored before any guessing, and a `query` that is not SQL
  is never a write). A step whose verb changes things is ticked only after a landed write (an
  http write needs a numeric top-level 2xx status) whose parsed target matches the step's
  endpoint path exactly, file, table or recipient, with a write type that fits. One write counts
  for one step, and a second `plan.done` in one turn cannot spend the next step's write. A
  step that both writes and replies ("email the summary and reply with the id") needs the write
  and then the final reply. A pure final-reply step needs no tool call. `plan.done` and the run
  end apply the same check: the model is told which step is unproven, and a run with an
  unproven step, or whose plan file cannot be read, leaves the plan `active` and ends with
  status `error` (reason `unproven_steps`), keeping the reply. A result with an `error` field
  does not land, and a read that answered a non-2xx status does not count. Steps keep their full
  text (up to 1000 characters) so targets and the reply half are never cut off.
- Each ticked step records what showed it: `<!-- evidence: tc_… -->` (or `reply`) after the step
  marker in the plan file. `planloop-contract` exposes it as `PlanStep.evidence`. It is a body
  comment, so the plan schema and `cases.json` are unchanged. `tools.plan_steps` in
  `config.schema.json` is unchanged and still on by default.

### Changed

- The planner prompt asks for one step per repeated item (one per bill, say) instead of copying
  the request's endpoint list into one step.

- macOS socket bind: the socket is linked into place with `hard_link` instead of `rename`, so a
  socket another daemon created meanwhile is never replaced. The temporary socket is bound in a
  private 0700 directory `.bXXXX`. If that temporary path would exceed the Unix socket path
  limit, binding fails with a clear error; nothing is bound outside the private directory, and
  cleanup only removes what the bind itself created. Leftover `.bXXXX` (and 0.1.0
  `.bXXXXXXXX`) directories from a crash mid-bind are removed on the next bind only when the
  name matches that format exactly and the socket inside refuses connections.
- `.gitleaks.toml`: allow-list the known invented `a8Fk…` test key at its old
  `crates/skipper-contract/src/secrets.rs` path on the `v0.1` branch, and the exact fake
  value in the trace replay fixture `contract/fixtures/trace-replay/invalid/secret-in-args.jsonl`
  for the `curl-auth-header` rule (gitleaks 8.21.2).
- CI: GitHub Actions pinned by commit SHA; `timeout-minutes: 30` on the exeat-e2e job.
- The CLI crate is named `planloop` (was `planloop-cli`) and lives in `crates/planloop`, so
  `cargo install planloop` installs the `planloop` command. The binary and the `planloop_client`
  library are unchanged.
- `docs/RELEASING.md` lists the v0.1.0 release steps, and a manual `publish.yml` workflow publishes
  the crates to crates.io in dependency order.

## [0.1.0] - Unreleased

The first release: three crates (`planloop-contract`, `planloopd`, `planloop`) and two binaries
(`planloopd`, `planloop`).

### Added

- `planloop-contract`: JSON Schemas (`urn:planloop:schema:1:*`) and fixtures for the trace, plan,
  session summary and config, validators, a front matter parser and the key tripwire. The schemas
  are embedded in the crate, so the published package needs nothing from the repository.
- `planloopd`: the daemon on a 0600 Unix socket (HTTP/1.1, JSON, SSE). Each message starts a run
  that adds a step to a Markdown plan, re-reads the plan before the model call, streams the reply,
  runs tools under the approval policy, appends to `trace.jsonl` and ticks the step. The SQLite
  index is derived and rebuilt on start.
- Local model aliases (Ollama, mlx_lm.server, LM Studio) with fallback.
- MCP tools over stdio, including Musterbook memory. Memory writes and appends always wait for
  approval.
- `exeat.run` for sandboxed coding work, gated by an empty-by-default project allow-list, with
  exeat approvals forwarded.
- Frontier models through exeat's egress (Anthropic through a Messages adapter, OpenAI and xAI
  through chat completions), tested against the real exeat code at a pinned commit.
- `planloop` CLI with `init`, `chat`, `cancel`, `approve`, `deny`, `models`, `tools`, `memory`,
  `paths`, `validate`, `--version` and `--help`. `planloopd --version` and `--print-paths`.
- Apache-2.0 `LICENSE`, `CONTRIBUTING.md`, `SECURITY.md` and this changelog.
- A `.gitleaks.toml` that allow-lists only the invented test key `a8Fk29xQzLm4Rt7Vb3Nc`, and only in
  `contract/fixtures/secrets/cases.json`, and a `deny.toml` for `cargo deny check`.
- crates.io metadata (description, license, repository, readme, keywords, categories) and
  versioned path dependencies, so each crate packages on its own.
- CI on Linux and macOS: fmt, clippy, tests, a locked release build, `cargo package` and
  `cargo deny`, plus the end-to-end job against exeat.
- App icon in `assets/icon`: a white paper tile with a navy loop and check, subtle grain (SVG,
  1024 px PNG, `.icns` and iconset).

### Changed

- Minimum Rust is 1.89 (was 1.88), which `rusqlite` 0.41 needs.
- Time formatting uses `jiff` instead of `chrono`, which is unmaintained (RUSTSEC-2026-0543).

### Fixed

- macOS: `planloopd` no longer changes the process-wide umask to create its 0600 socket, which
  could race files other threads were creating (it broke the e2e tests on macOS). It binds inside
  a fresh 0700 directory and renames the socket into place. Linux keeps the thread-local umask.

### Security

- `rusqlite` 0.41 bundles SQLite 3.54, which fixes RUSTSEC-2026-0459 (uninitialized page-cache
  memory with a mismatched `-wal` file).
- The invented test key in the `secrets.rs` unit test is split so it no longer matches gitleaks.
  `contract/fixtures/secrets/cases.json` is unchanged (shared with Musterbook).

[Unreleased]: https://github.com/shipyard-media/planloop/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/shipyard-media/planloop/releases/tag/v0.1.0
