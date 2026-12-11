# Skipper and skipperd: spec (schema 1)

Status: draft for Todd's review, Dec 11, 2026. Nothing here is published. Skipper is a standalone product: its own home folder, socket, cache, schema ids and binaries, with no shared umbrella root (Todd, Dec 11 12:09 PM PST; see §1.3).

## 0. How to read this

Every point carries a tag.

- **[contract]** is stated in a source I read. The source is cited: **P** is the Grok Bot page "Mac-first open-source agent stack: architecture and interop contract" (canvas `af14bce9-5d2d-48bd-af48-35fd274c69aa`, Dec 11 2026 11:42 AM PST, "Draft v0.1"); **B** is Grok Bot's brief to Skipper (Grok Bot transcript, 11:43 AM); **X** is exeat's repo, `github.com/toddw/exeat` (public, Apache-2.0), read from the box copy in `/workspace/stack-contract/exeat` (`docs/API.md`, `docs/ARCHITECTURE.md`, `crates/exeat-core`); **T** is Todd's standalone-layout decision relayed by the parent at 12:09 PM PST, which overrides P's single shared root; **H** is the Hashmark facts the Steve Jobs bot posted at 11:43 AM (transcript `cb36a693…`, position 2197) and the parent's correction.
- **[proposed]** is my design. Nobody agreed to it. The contract page is itself a draft, so "contract" means "in the current draft", not "signed off".

Where the page and a later correction disagree, the correction wins and I say so (§1.3).

## 1. Sources and what changed

### 1.1 Read
- P (full text), B (Grok Bot transcript tail, positions 1223-1239).
- X: `docs/API.md`, `docs/ARCHITECTURE.md`, `Cargo.toml`, `exeat-core` (policy, audit, redact). GitHub check: `toddw/exeat` exists (public, Rust, Apache-2.0, pushed Dec 11). Hashmark has its own repo (MIT, Swift). **No repo named skipper, stack-contract, logbook or almanac existed** when I checked.
- Not found anywhere: a file called CONTRACT.md or any `skipperd` mention on the box outside P and B. The `stack-contract` repo that P proposed was dropped: shared schemas are verbatim copies (§11).

### 1.2 Contract facts I rely on
| Fact | Source |
|---|---|
| Plain files are the source of truth; the index is derived and deletable | P principles |
| Skipper's files live under `~/Skipper` (`$SKIPPER_HOME`); each product has its own root (Almanac: `~/Almanac`) | T (overrides P's single root) |
| Each daemon: Unix socket mode 0600, HTTP/1.1, JSON bodies, SSE; errors are `{"error":"..."}` | P, X `docs/API.md` |
| skipperd socket `~/Library/Application Support/Skipper/skipper.sock` (0600, dir 0700), `$SKIPPER_SOCKET` override; index `~/Library/Caches/Skipper/index.sqlite`, `$SKIPPER_CACHE` override | T |
| Schema ids `urn:skipper:schema:1:<name>` for `common`, `trace-event`, `plan`, `session-summary`, `config` | T |
| exeat socket `~/.exeat/exeat.sock` (0600) plus `127.0.0.1`, same routes | X |
| Models only via an OpenAI-compatible `/v1`; tools only via MCP (protocol 2025-06-18, accept older) | P |
| Ollama `:11434`, mlx_lm.server `:8080`, LM Studio `:1234` | P |
| IDs: `conv_`, `run_`, `tc_` are Skipper's; exeat owns `ses_`, `sbx_`, `ap_` | P, B, X |
| Trace envelope `{v,ts,conv,run,seq,type,...}` and the event type list | P |
| Real keys only in `~/.exeat/secrets.env`; nothing else reads it | P, X |
| exeat approvals/audit/event shapes | X `docs/API.md` |
| Frontier aliases blocked until exeat egress (E1) | B, P |

### 1.3 Corrections that override the page
- **Standalone layout** (T, 12:09 PM PST): no umbrella root, path, schema id or binary name. Skipper owns `~/Skipper`, its socket under Application Support and its index under Caches. Almanac owns `~/Almanac` and indexes Skipper's `plans/` only as an optional extra root. skipperd finds Almanac only through `tools.mcp_servers` in `config.yaml` and runs fine without it. P's single shared `index.sqlite` is gone: each product keeps its own.
- **Hashmark** (H, from the Hashmark developer, Dec 11 11:59 AM PST, which replaces both the page and an earlier correction):
  - **Live reload:** the watcher uses kqueue on the file and on its parent folder, re-arms when the inode changes (so temp-then-rename works), debounces over 8 ms, gives an empty file a 0.12 s grace period, and keeps the scroll position.
  - **Front matter** is hidden by default. "Show Front Matter" renders flat keys as a key/value table, so **plan front matter must stay flat**. `<!-- step:sN -->` comments are dropped by the sanitizer and never show.
  - **`hashmark mcp` (stdio) has shipped since v1.0.2**, in the DMG and Homebrew builds only (not the App Store). Its tools are render_markdown, render_html, outline, stats, validate, export_html, export_pdf and open_in_hashmark. `hashmark --json` exists too. `validate` checks math, Mermaid, tables, links and anchors, **not front matter**, so our own schemas stay the front matter validator.
  - **There is still no URL scheme.** The page's asks H1 (URL scheme) and H3 stay open as asks. H2 (front matter `validate`) is not needed because our schemas cover it. H4 (minimal tick writes) is still worth confirming.
  - Skipper's base stays plain Markdown plus atomic writes plus file watching. `hashmark mcp` is an optional extra: a `trust: host` server in `config.yaml` when installed, not a dependency.
- The earlier "hashmark not shipped" note in this spec was wrong and is corrected above. Grok Bot's 11:57 AM note calls the exeat repo private, but GitHub showed `toddw/exeat` as public when I checked at 11:45 AM. Either way, build on its interfaces.

## 2. Responsibilities and non-goals

**Skipper owns** [contract: P, B]: the agent loop (message, plan, model, tool calls, trace, repeat); conversations and runs; plan files; Wake traces (`sessions/<conv_id>/trace.jsonl`) and the derived index; the minimal model client (Tide-minimal: aliases from `config.yaml`); `skipper chat` CLI; event fan-out on `GET /v1/events`.

**Skipper never** [contract]: reads `~/.exeat/secrets.env`; holds a real key (it may hold `exeat-placeholder-…` values); approves anything (exeat is the only approver); runs risky code on the host.

**exeat owns** [contract: P, X]: sandboxes, policy, network allow-list, key injection, approvals, the audit log (`~/.exeat/audit.jsonl`). Skipper asks; exeat decides.

**Hashmark owns** [contract: P, H]: showing Markdown, live. It is a reader/editor of the same files, not an API Skipper calls.

**Almanac** (formerly Logbook; separate bot) owns [contract: P, B, T]: memory, skills, routines and its MCP server, under its own root `~/Almanac`. Skipper writes `plans/`; Almanac may index them read-only as an optional extra root. Skipper reaches Almanac only as an MCP server named in `config.yaml`.

**Non-goals for v0.1** [contract: B]: Mac app, scheduler, multi-agent, computer use, vector search. [proposed] also: no auth beyond socket permissions, no TCP listener, no remote access (Tailscale is later), no Windows/Linux packaging.

## 3. Filesystem layout Skipper reads and writes

```
~/Skipper/                           $SKIPPER_HOME                                       [T]
  config.yaml                        Skipper reads (model aliases, MCP servers)          [contract: P; location T]
  plans/<date>-<slug>.md             Skipper writes; humans edit; Hashmark shows live    [contract]
  sessions/<conv_id>/trace.jsonl     append-only, Skipper writes                         [contract]
  sessions/<conv_id>/summary.md      written at run end        [contract: exists; format proposed]

~/Library/Application Support/Skipper/   0700                    $SKIPPER_SOCKET overrides the socket path [T]
  skipper.sock                       0600
  skipperd.pid                       [proposed]

~/Library/Caches/Skipper/                                        $SKIPPER_CACHE (a directory) [T]
  index.sqlite                       derived, deletable

~/Almanac/                           Almanac's; Skipper only through MCP [T]
```
Off macOS (Linux, CI) [proposed]: socket `$XDG_RUNTIME_DIR/skipper/skipper.sock`, else `$SKIPPER_HOME/.run/skipper.sock`; cache `$XDG_CACHE_HOME/skipper`, else `~/.cache/skipper`. Every location is resolved in one place, `skipper_contract::paths::Paths`, shared by skipperd and the CLI. `skipperd --print-paths` and `skipper paths` show the result. skipperd refuses a socket path of 104 bytes or more (macOS `sun_path` limit) and a `SKIPPER_HOME` inside `~/.exeat`. It always sets its own socket directories to 0700; if `SKIPPER_SOCKET` points into an existing directory it did not create, it leaves that directory alone and warns when others can read it.

**config.yaml location** (decided): `$SKIPPER_HOME/config.yaml`, next to the files it describes, not under Application Support, so it is a plain file you can edit, diff and back up with the rest.

Rules:
- All Markdown writes: temp file in the same directory, `fsync`, `rename` [contract: B, P]. Temp names start with `.` and end `.tmp` so file watchers can ignore them [proposed]. Trace appends use `O_APPEND`, one `write` per line, newline-terminated [proposed].
- Plan: Skipper owns front matter and step ids; a person may tick boxes and add or reword steps; Skipper re-reads the file before each model call and treats edits as instructions [contract: P]. Skipper re-reads and merges before every write; if the file changed since last read, it re-reads first, never overwrites [proposed].
- A reader accepts `schema: N` up to its own and refuses higher with no writes [contract: P versioning].
- Sandboxes never get the whole root [contract: P].

### 3.1 Formats (schemas in `contract/schemas/`)
| File | Schema | Status |
|---|---|---|
| plan front matter `schema,id(plan_),status(draft/active/done/cancelled),conv,owner` + task list with `<!-- step:sN -->` | `plan.schema.json` | fields **[contract: P]**; optional `run,title,created,updated` **[proposed]**; unique step ids **[proposed]** |
| trace event envelope + 12 event types | `trace-event.schema.json` | envelope and type list **[contract: P]**; per-type required fields **[proposed]** (P lists topics only) |
| trace cross-line rules (see §6) | `skipper-contract::validate_trace_replay` | **[proposed]** |
| `summary.md` front matter | `session-summary.schema.json` | **[proposed]** |
| `config.yaml` | `config.schema.json` | shape **[contract: P]**; remote-alias-needs-`secret` and `tool_calls` **[proposed]** |
| ids, timestamp, relative path, `source`, `toolRef`, `toolCall`, `tags`, `sha256`, flat front matter values | `common.schema.json` | prefixes **[contract]**; id body 4-32 alphanumerics **[proposed]**, except `mem_` = 26-char ULID body and the defs shared with Almanac **[agreed with Almanac, §11]** |

## 4. Process, socket and HTTP/SSE API

**Process** [contract]: `skipperd`, Rust, one binary. Listens only on its Unix socket (§3; default `~/Library/Application Support/Skipper/skipper.sock`) [T]. [proposed] Startup: create the socket directory 0700, remove a stale socket only if nothing answers on it, bind, `chmod 0600` before accepting; `umask 077` throughout. HTTP/1.1 with JSON and SSE (`text/event-stream`, `: keepalive` comments every 15 s, matching exeat). Errors `{"error":"..."}` with non-2xx. Clients ignore unknown fields.

Routes in **[contract: P, B]** list (request/response bodies are **[proposed]** unless noted):

| Route | Body / response |
|---|---|
| `GET /v1/health` | `{ok:true,name:"skipper",api_version:1,capabilities:["chat","sse","plans"],home,socket,index,config:{ok,default_alias,mcp_servers:[names]},exeat:{reachable,api_version?}}`. Shape from P; `capabilities` content proposed. exeat's own health lacks `api_version`/`capabilities` until ask E5 lands, so `exeat.reachable` is derived by a successful call [proposed] |
| `POST /v1/conversations` | `{}` or `{"title"?}` → `201 {"id":"conv_…","created":ts}` |
| `GET /v1/conversations` | `{"conversations":[{id,created,title?,last_run?}]}` [proposed; listed only for the CLI] |
| `POST /v1/conversations/{id}/messages` | `{"content":"…","alias"?}` → `202 {"run":"run_…","plan":"plans/….md"}`. Starts a run; progress arrives on events |
| `GET /v1/runs/{id}` | `{id,conv,state:"running"|"success"|"error"|"cancelled",alias,plan,trace,started,ended?}` |
| `POST /v1/runs/{id}/cancel` | `200` run record; `409` if already ended (same convention as exeat's second decision = 409) |
| `GET /v1/events` | SSE. Each event is one JSON object on a `data:` line, tagged union with `type`, as exeat does |
| `GET/POST /v1/approvals…` | M3: pass-through to exeat so one client connection suffices [contract: P]. Skipper never approves itself |
| `GET /v1/tools` | Built in M2. Starts each `trust: host` MCP server from `config.yaml`, runs `initialize` + `tools/list`, stops it. Returns `{servers:[{name,trust,command,status:"ok"|"error"|"not started…",tools?:["server.tool"],error?}],memory_server}`. `memory_server` is the first server exposing `memory.search` (Almanac when configured), else `null`. Sandbox servers are listed, not started [proposed] |
| `GET /v1/memory/search?q=` | M4: pass-through to Almanac's `memory.search` over MCP [contract: P, B] |
| `GET /v1/routines`, `POST /v1/routines/{name}/run` | Watch, later; out of v0.1 [contract: P] |

**SSE event types** [proposed, modelled on exeat's `{"type":"audit","event":{…}}` / `{"type":"approval","approval":{…}}`]. P lists the tags `run, message, tool, approval, audit`:
```
data: {"type":"run","run":{"id":"run_8fa2","conv":"conv_01JF8Q","state":"running","plan":"plans/2026-12-11-fix-billing.md"}}
data: {"type":"message","conv":"conv_01JF8Q","run":"run_8fa2","role":"assistant","delta":"Hel"}      // streamed token deltas
data: {"type":"message","conv":"conv_01JF8Q","run":"run_8fa2","role":"assistant","content":"Hello."}  // final
data: {"type":"tool","run":"run_8fa2","tc":"tc_0c1","tool":"shell.exec","state":"started"|"finished","ok":true,"summary":"…"}
data: {"type":"approval","approval":{…exeat's record verbatim…}}     // forwarded
data: {"type":"audit","event":{…exeat's record verbatim…}}          // forwarded
```
Every trace line is also an event source: the SSE `run`/`tool`/`message` events are derived from trace lines, so a client that misses events can resync from `trace.jsonl` [proposed]. `GET /v1/events?conv=conv_…` filters [proposed]; resume with `Last-Event-ID` equal to the trace `seq` [proposed].

## 5. The loop

[contract: B] message → write/update `plans/<date>-<slug>.md` → model → MCP tool calls → trace → repeat until done or cancelled. Detail, all **[proposed]** unless tagged:

1. `POST …/messages`: append `message{role:user}`; create `run_`; emit `run.start` (alias, plan path) [contract: event types].
2. **Plan**: first turn the model is asked for a short plan; Skipper writes `plans/<yyyy-mm-dd>-<slug>.md` atomically with front matter and `- [ ] … <!-- step:sN -->` items. Before every later model call Skipper re-reads the plan; human edits become context. Status moves draft → active → done/cancelled.
3. **Model call**: `POST {base_url}/chat/completions` with `stream:true` to the alias's endpoint (OpenAI chat format, tools in OpenAI `tools` form) [contract]. Trace `model.request` / `model.response` (alias, resolved model, tokens, ms; never headers or keys) [contract]. Per-alias `tool_calls: auto|native|text`; `auto` probes once and falls back to a plain-text tool format [contract: P says detect per alias; mechanism proposed].
4. **Tool call**: model returns a call → name `server.tool`, id `tc_…`, trace `tool.call` (args redacted) → execute through an MCP client (stdio, protocol 2025-06-18) → trace `tool.result` → feed result back. `trust: host` servers (first-party: almanac, `hashmark mcp`) run as host child processes; `trust: sandbox` servers run inside an exeat sandbox (needs E3) [contract: P]. **M2 has no tools.**
5. **Risky actions** (M3). The design follows exeat's socket API, which is the contract; its MCP server is only a thin wrapper [contract: Grok Bot note, 11:57 AM; X `docs/API.md`]. skipperd **drives exeat through `POST /v1/runs` and subscribes to exeat's `GET /v1/events` for approvals**. It does not build its own sandbox channel. Details in §10.1.
6. **Termination**: model returns no tool calls → `message{assistant}`, plan steps ticked by Skipper, `run.end{status,totals}`, write `summary.md`. Cancel: stop reading the model stream, close MCP calls, cancel pending approvals if exeat allows, `run.end{cancelled}`. Max steps per run (default 25) and a wall-clock cap [proposed].
7. **Crash safety** [proposed]: trace is the log of record. On start, skipperd finds runs with `run.start` but no `run.end` and appends `run.end{status:error}` plus a `message{system}` note. Index rebuild reads traces; the index is never needed for correctness [contract: P].

**Secrets** [contract]: `config.yaml` holds secret *ids* only (`secret: anthropic`). A frontier alias works only when exeat's egress listener exists (E1); until then skipperd refuses the alias with `{"error":"alias frontier/default needs exeat egress (E1); not available"}` [contract: B "blocked"]. The conformance suite rejects key-like strings in traces, plans, front matter and config, and error output never echoes them [proposed].

## 6. Trace and conformance (milestone 1, built)

Envelope [contract: P]: `{"v":1,"ts":…,"conv":…,"run":…,"seq":N,"type":…}`. Types [contract: P]: `run.start run.end message model.request model.response tool.call tool.result approval.requested approval.resolved memory.read memory.write file.change`. Unknown types validate on the envelope only (readers treat unknown enum values as opaque) [contract: P versioning].

Cross-line rules **[proposed]**, enforced by `validate_trace_replay`: one `conv` per file; `seq` is 1,2,3… with no gaps (**per conversation file**, not per run; P's example is ambiguous); timestamps never go backwards (compared as instants, so `-08:00` and `Z` mix); each run begins with `run.start` and nothing follows its `run.end`; `tc` ids are unique and each `tool.result` answers an open call; no call left open at `run.end`; each `approval.resolved` answers an open request; no key-like strings anywhere.

`crates/skipper-contract/tests/conformance.rs` runs every fixture under `contract/fixtures/<kind>/{valid,invalid}/` (84 files) and also pins the *reason* for the key invalid replays so a fixture cannot go red for the wrong cause. Other projects can copy `contract/` and run the same loop in CI [contract: P asked for a shared conformance suite; with no shared repo, each product runs its own on verbatim copies (§11)].

## 7. SQLite index (derived)

[contract: P] WAL, `PRAGMA user_version` is the schema version, rebuilt from files when version or content hash disagrees, holds nothing that exists nowhere else. [T] Skipper's index is its own file, `~/Library/Caches/Skipper/index.sqlite` (`$SKIPPER_CACHE`); Almanac keeps its own. Nothing is shared, so there is no lock contention or table-prefix question. Tables (`skipper_runs`, `skipper_events`, plus `skipper_meta`) are rebuilt from traces when `user_version` or a trace's size/mtime changes [built in M2]. `busy_timeout` 5 s, WAL.

## 8. Config (`$SKIPPER_HOME/config.yaml`, default `~/Skipper/config.yaml`)

Shape [contract: P]; validated by `config.schema.json`:
```yaml
schema: 1
models:
  default: local/coder
  aliases:
    local/coder:      { base_url: "http://127.0.0.1:11434/v1", model: "<ollama model>" }
    local/fast:       { base_url: "http://127.0.0.1:8080/v1",  model: "<mlx repo or path>" }
    local/chat:       { base_url: "http://127.0.0.1:1234/v1",  model: "<lm studio model>" }
    frontier/default: { base_url: "https://api.anthropic.com", model: "<id>", secret: anthropic }
  fallback: [local/coder]
tools:
  mcp_servers:
    almanac:  { command: "almanac", args: ["mcp"], trust: host }    # optional
    hashmark: { command: "hashmark", args: ["mcp"], trust: host }   # optional
```
Note: P's example has `frontier/default:{ base_url…` with no space after the colon, which is not valid YAML; fixtures use the corrected form. `tools.mcp_servers` is a map from server name to `{command, args?, trust: host|sandbox}`. The name is the `server` in `server.tool`, so Almanac is whatever server is named here; there is no hard-coded path or discovery [T]. If it is absent, skipperd runs normally and `/v1/tools` says `memory_server: null`; a server that fails to start is reported, never fatal [built in M2]. [proposed] `tool_calls: auto|native|text` per alias; env overrides `SKIPPER_HOME`, `SKIPPER_SOCKET`, `SKIPPER_CACHE`; config is re-read on every message (no restart needed); `hashmark mcp` (shipped since v1.0.2 in the DMG and Homebrew builds) can be listed as a `trust: host` server; it is optional (§1.3).

## 9. Crate and repo layout [proposed]

```
skipper/                      (repo name and org unchecked; Apache-2.0)
  Cargo.toml                  workspace
  contract/schemas/{common,trace-event,plan,session-summary,config}.schema.json   JSON Schema 2020-12, $id urn:skipper:schema:1:<name>
  contract/fixtures/<kind>/{valid,invalid}/…
  contract/fixtures/secrets/cases.json   verbatim copy of Almanac's tripwire cases
  crates/skipper-contract     schemas embedded, paths (every location), front matter + plan-step parsing, replay validator, key tripwire, RFC 3339 parse
  crates/skipperd             daemon: server, loop, model client, MCP discovery client, trace writer, index
  crates/skipper-cli          `skipper` binary and blocking socket client: validate, chat, health, tools, paths, init
```
[proposed] M2 deps: `tokio`, `hyper` (HTTP/1.1 over `UnixListener`; keeps the SSE code small), `reqwest` (rustls, for model endpoints), `rusqlite` (bundled), `ulid`. Reuse exeat-core only for audit/approval *types* if they can be consumed as a git dependency without pulling the proxy (exeat-core depends on serde, serde_json, serde_yaml, chrono only), and the idea of its `redact()`; otherwise copy the five types and pin to X's `docs/API.md` [contract: B says "reuse exeat-core types where they fit" in P]. No shared contract repo: shared schemas are verbatim copies (§11).

## 10. Milestones (from B; detail proposed)

| M | Scope | Exit check |
|---|---|---|
| **M1** (done) | Contract skeleton: 5 schemas, fixtures (now 84), conformance + replay tests, workspace that compiles, `skipper validate` | `cargo test --workspace` green (see report) |
| **M2** (done, commit `9c9ced2`) | `skipperd` + `skipper chat`, no tools, `trace.jsonl`, plan file updated atomically, derived index, recovery | 13 end-to-end tests against a mock server (including the standalone layout and Almanac present/absent), and a real Ollama 0.40.22 + Qwen2.5-0.5B smoke run on this box. Not yet checked against Hashmark on a Mac |
| **M3** | Risky work through exeat: an `exeat.run` tool that calls `POST /v1/runs`, approvals from exeat's `/v1/events`, results back to the model | §10.1. Uses only shipped exeat routes |
| **M4** | Memory via Almanac MCP (found through `tools.mcp_servers`; discovery already built): read before each run, write facts after; `memory.read/write` trace events; `/v1/memory/search` | Almanac's MCP server answered `/v1/tools` on this box with 6 tools |
| **M5** | Frontier alias through exeat egress | Needs E1 |

### 10.1 M3: driving exeat (design, proposed on top of shipped routes)

exeat surface used [contract: Grok Bot's 11:57 AM note; X `docs/API.md`]:
- **Socket:** `~/.exeat/exeat.sock`, or `$EXEAT_SOCKET` (0600). skipperd only connects to it and never opens anything else under `~/.exeat`.
- **Routes:** `GET /v1/health`, `GET`/`POST /v1/sessions`, `POST /v1/runs`, `POST /v1/sessions/{id}/stop`, `GET /v1/stats`, `/v1/setup`, `/v1/ollama`, `GET /v1/approvals`, `POST /v1/approvals/{id}/approve|deny`, `GET /v1/decisions`, `GET /v1/audit`, `GET /v1/events` (SSE).
- **Approval events:** `{"type":"approval","approval":{id,session_id,label,detail,created,state:"pending"|"approved"|"denied"|"expired",host}}`.

The loop [proposed]:
1. **`exeat.run` tool.** The model gets one tool, `exeat.run {agent, task, project, model?}`. skipperd checks `project` against an allow-list in `config.yaml` (default: none). It writes `tool.call` (`tool: "exeat.run"`, `tc_…`), then calls `POST /v1/runs`. The response is the session record (`id: sbx_…`, `status`, `command`), and skipperd adds `sandbox: sbx_…` to the trace.
2. **Approvals.** One long-lived subscription to exeat's `GET /v1/events` per skipperd. On a `pending` approval, skipperd writes `approval.requested` (`approval: ap_…`, `label`, `tc`) and forwards the event on its own `/v1/events` as `{"type":"approval",…}`, verbatim. On `approved`, `denied` or `expired`, it writes `approval.resolved`. Skipper never approves; the person approves in the exeat app or with `skipper approve` through exeat's own route.
3. **Completion.** skipperd polls `GET /v1/sessions` (or watches `audit` events with `channel: exit`) until the `sbx_` turns `exited`. It writes `tool.result` with `ok: exit_code == 0` and `summary` (`last_line`, which exeat already strips and key-redacts), and gives the model the summary. `POST /v1/runs/{id}/cancel` on Skipper calls exeat's `POST /v1/sessions/{sbx}/stop`.
4. **Local models in the sandbox:** `model` maps to exeat's optional local model or server fields. Frontier still waits for E1.
5. **Host MCP tools** (`trust: host`: almanac, hashmark mcp) run as skipperd child processes over stdio. Everything else is reached only through `exeat.run`, so arbitrary MCP servers in a sandbox (the page's ask E3) are deferred, not required for M3.

Asks, re-scoped:
- **E2 (host approvals)** is mostly covered: approvals already exist and stream on `/v1/events`. What's left: Skipper-originated approvals for host tools with side effects (`kind: tool`, for example `mail.send`). That waits until such a tool exists.
- **E5** (`api_version` and `capabilities` in health) is still useful so skipperd can detect features.
- **E4** (audit fields `actor`, `run`, `tool`) and **E3** (stdio attach) are nice to have, not blockers.
- **E1 egress** still gates M5. **E6 policy v2** is optional for M3.
- Hashmark asks H1 and H3 are still open (§1.3).

Per the parent, no messages go to other bots yet.

## 11. Shared with Almanac

Agreed for schema 1 [contract: Almanac via the parent, 12:01-12:09 PM PST]. Shared schemas are **verbatim copies**, with no separate contract repo. Our ids are `urn:skipper:schema:1:<name>`; Almanac's own are `urn:almanac:schema:1:<name>`.

1. **Copies.** Almanac embeds verbatim copies of our `common.schema.json` and `plan.schema.json` in its `schemas/contract/`. Almanac's own `almanac-common` defines `source`, `tags`, `toolRef` and `kebabName`, and ours carries the same four, byte-identical. `crates/skipper-contract/tests/almanac_shared.rs` checks all of it against an Almanac checkout (`$ALMANAC_DIR`, else a sibling `../almanac`), ignoring `$id` lines: each copied file must match ours, every overlapping `$defs` entry must be equal, and `fixtures/secrets/cases.json` must be byte-identical. On drift it lists the differences. With no checkout it skips and says so. Last run: 2 copied files, 4 overlapping defs and cases.json, all identical.
2. **Common defs.** `mem_` + 26-char Crockford ULID. `relPath` is relative, uses `/` only, has no `..`, backslash or NUL, and has no leading `/` or `~`. Also `source` (`conv_/run_/tc_` id, `user`, `cli`, `mcp:<client>`, `import:<what>`), `toolRef` (`server.tool`, `*` allowed in policy), `toolCall` (`server.tool` with no wildcards, for trace events), `tags`, `kebabName`, `sha256` (64 hex), `flatScalar` and `flatValue`.
3. **Flat front matter.** Plan and session-summary front matter must be flat: every value is a scalar or a list of scalars, and nested maps or lists of maps are rejected (Hashmark shows flat keys as a table). Parsing accepts `---` or `...` as the closing line and stops looking after 1000 lines. `parse_front_matter_lenient` treats a file with no front matter as `{}`, which is what Almanac does for extra roots.
4. **Trace events.** `memory.read {path, mem, hash?}` and `memory.write {path, mem, hash, op?: write|append, source?}`. `memory.append` is `memory.write` with `op: append`. `tool.call.tool` uses `toolCall`. Skipper emits these when it calls Almanac's MCP tools (M4).
5. **Secret tripwire.** `find_secret` mirrors Almanac's rules: provider key prefixes, PEM blocks, `NAME=value` assignments to key-like names with high-entropy values, and `scheme://user:pass@host` URLs. `op://vault/item/field` 1Password references and `exeat-placeholder-…` values are allowed, but a line that also carries a real key is still refused. All 23 of Almanac's cases pass.
6. **Roots.** Almanac's root is `~/Almanac`. It indexes Skipper's `plans/` only as an optional extra root, read-only, and validates those files with the copied `plan.schema.json` (warnings only). Neither product hard-codes the other's paths.
7. **Tool names.** `server.tool` (for example `almanac.memory.search`), where `server` is the `tools.mcp_servers` key. The same names are used in skill `tools:` allow-lists and in `tool.call`.

## 12. Open questions (only Todd or other bots can answer)

1. **Repo** (Todd): which GitHub org and repo name for Skipper? (Decided: standalone product, names Skipper/skipperd, shared schemas as verbatim copies, Logbook is now Almanac.)
2. **seq scope and ids** (Todd/Almanac): is `seq` per conversation (what I built) or per run? `mem_` is now a ULID; should `conv_`/`run_`/`tc_` move to ULIDs too, or keep the 4-32 alphanumeric body?
3. **Linux defaults** (Todd): the macOS paths are decided. The Linux fallbacks (`$XDG_RUNTIME_DIR`, `$XDG_CACHE_HOME`) are my choice. Are they fine for CI and a future Linux build?
4. **exeat details for M3** (exeat bot):
   - **Task field name:** `POST /v1/runs` takes `task` per Grok Bot but `prompt` per `docs/API.md`. Which is it?
   - **Linking an approval to a run:** approval events carry `session_id`, which is exeat's daemon `ses_`, not the `sbx_`. Can approvals carry `sandbox` so skipperd can link them to a run without guessing?
   - **Run output:** is there a route for a run's full output, beyond `last_line`?
   - **Dependency:** may skipperd depend on exeat-core as a crate?

Smaller notes: no Hashmark URL scheme means Skipper cannot deep-link. For now it prints the plan path and may run `hashmark <file>` (the shipped CLI) only when the user asks. M2 keeps aliases loopback-only, so even a key-free model on another machine on the LAN is refused; is that right, or should LAN hosts be allowed?
