# Planloop and planloopd: spec (schema 1)

Status: draft for Todd's review, Dec 11, 2026. M1 to M5 are built for v0.1. exeat's PRs #1 to #3 are merged; M3 and M5 are pinned against exeat `7792e656e0d66a513f7045d794758152909fbedf` in the `shipyard-media/exeat` repo. M5's egress was tested against the real exeat egress code; M3 and the M5 binary path were tested against a mock, because the real `exeat daemon` needs Docker or Apple container, which this box does not have. Nothing here is published. Planloop is a standalone product: its own home folder, socket, cache, schema ids and binaries, with no shared umbrella root (Todd, Dec 11 12:09 PM PST; see §1.3).

## 0. How to read this

Every point carries a tag.

- **[contract]** is stated in a source I read. The source is cited: **P** is the Grok Bot page "Mac-first open-source agent stack: architecture and interop contract" (canvas `af14bce9-5d2d-48bd-af48-35fd274c69aa`, Dec 11 2026 11:42 AM PST, "Draft v0.1"); **B** is Grok Bot's brief to Planloop (Grok Bot transcript, 11:43 AM); **X** is exeat's repo, `github.com/toddw/exeat` (public, Apache-2.0), read from the box copy in `/workspace/stack-contract/exeat` (`docs/API.md`, `docs/ARCHITECTURE.md`, `crates/exeat-core`); **T** is Todd's standalone-layout decision relayed by the parent at 12:09 PM PST, which overrides P's single shared root; **H** is the Hashmark facts the Steve Jobs bot posted at 11:43 AM (transcript `cb36a693…`, position 2197) and the parent's correction.
- **[proposed]** is my design. Nobody agreed to it. The contract page is itself a draft, so "contract" means "in the current draft", not "signed off".

Where the page and a later correction disagree, the correction wins and I say so (§1.3).

## 1. Sources and what changed

### 1.1 Read
- P (full text), B (Grok Bot transcript tail, positions 1223-1239).
- X: `docs/API.md`, `docs/ARCHITECTURE.md`, `Cargo.toml`, `exeat-core` (policy, audit, redact). GitHub check: `shipyard-media/exeat` (Rust, Apache-2.0). Hashmark has its own repo (MIT, Swift). **No repo named planloop, stack-contract, logbook or musterbook existed** when I checked.
- Not found anywhere: a file called CONTRACT.md or any `planloopd` mention on the box outside P and B. The `stack-contract` repo that P proposed was dropped: shared schemas are verbatim copies (§11).

### 1.2 Contract facts I rely on
| Fact | Source |
|---|---|
| Plain files are the source of truth; the index is derived and deletable | P principles |
| Planloop's files live under `~/Planloop` (`$PLANLOOP_HOME`); each product has its own root (Musterbook: `~/Musterbook`) | T (overrides P's single root) |
| Each daemon: Unix socket mode 0600, HTTP/1.1, JSON bodies, SSE; errors are `{"error":"..."}` | P, X `docs/API.md` |
| planloopd socket `~/Library/Application Support/Planloop/planloop.sock` (0600, dir 0700), `$PLANLOOP_SOCKET` override; index `~/Library/Caches/Planloop/index.sqlite`, `$PLANLOOP_CACHE` override | T |
| Schema ids `urn:planloop:schema:1:<name>` for `common`, `trace-event`, `plan`, `session-summary`, `config` | T |
| exeat socket `~/.exeat/exeat.sock` (0600) plus `127.0.0.1`, same routes | X |
| Models only via an OpenAI-compatible `/v1`; tools only via MCP (protocol 2025-06-18, accept older) | P |
| Ollama `:11434`, mlx_lm.server `:8080`, LM Studio `:1234` | P |
| IDs: `conv_`, `run_`, `tc_` are Planloop's; exeat owns `ses_`, `sbx_`, `ap_` | P, B, X |
| Trace envelope `{v,ts,conv,run,seq,type,...}` and the event type list | P |
| Real keys only in `~/.exeat/secrets.env`; nothing else reads it | P, X |
| exeat approvals/audit/event shapes | X `docs/API.md` |
| Frontier models only through exeat egress (E1); Todd moved M5 into v0.1 on Dec 11 | B, P, parent 2:17 PM |

### 1.3 Corrections that override the page
- **Standalone layout** (T, 12:09 PM PST): no umbrella root, path, schema id or binary name. Planloop owns `~/Planloop`, its socket under Application Support and its index under Caches. Musterbook owns `~/Musterbook` and indexes Planloop's `plans/` only as an optional extra root. planloopd finds Musterbook only through `tools.mcp_servers` in `config.yaml` and runs fine without it. P's single shared `index.sqlite` is gone: each product keeps its own.
- **Hashmark** (H, from the Hashmark developer, Dec 11 11:59 AM PST, which replaces both the page and an earlier correction):
  - **Live reload:** the watcher uses kqueue on the file and on its parent folder, re-arms when the inode changes (so temp-then-rename works), debounces over 8 ms, gives an empty file a 0.12 s grace period, and keeps the scroll position.
  - **Front matter** is hidden by default. "Show Front Matter" renders flat keys as a key/value table, so **plan front matter must stay flat**. `<!-- step:sN -->` comments are dropped by the sanitizer and never show.
  - **`hashmark mcp` (stdio) has shipped since v1.0.2**, in the DMG and Homebrew builds only (not the App Store). Its tools are render_markdown, render_html, outline, stats, validate, export_html, export_pdf and open_in_hashmark. `hashmark --json` exists too. `validate` checks math, Mermaid, tables, links and anchors, **not front matter**, so our own schemas stay the front matter validator.
  - **There is still no URL scheme.** The page's asks H1 (URL scheme) and H3 stay open as asks. H2 (front matter `validate`) is not needed because our schemas cover it. H4 (minimal tick writes) is still worth confirming.
  - Planloop's base stays plain Markdown plus atomic writes plus file watching. `hashmark mcp` is an optional extra: a `trust: host` server in `config.yaml` when installed, not a dependency.
- The earlier "hashmark not shipped" note in this spec was wrong and is corrected above. Grok Bot's 11:57 AM note calls the exeat repo private, but GitHub showed the exeat repo as public when I checked at 11:45 AM. Either way, build on its interfaces.

## 2. Responsibilities and non-goals

**Purpose** [T, Dec 13 2026; replaces the small-models framing]: keep any model, local open-weight or frontier, on the person's task as part of a personalized agent flow. Small models tend to lose their place in a multi-step task; frontier models tend to claim done early, skip a step or drift off scope. The plan file on disk and the evidence check on every step address both. planloop stays a thin loop: personalization comes from Musterbook (memory and skills, over MCP) and from the person's own edits to the plan, not from state planloop keeps.

**Default loop** [proposed; personal-agent design of Dec 14 2026, §1]: the default is the plain tool loop, where the plan is a tool the model may use (`plan.update`). The per-step evidence check is the enforced plan loop, turned on with `tools.plan_steps: true` (§5 step 2).
**How it is measured** [T]: the main measure is honesty, not a benchmark score. A run must never end as done with a step that no tool call proved (a false done). That is checked the same way for every model, with a fixed task set run on a small open model, a mid-size open model and a frontier model, and is reported with the plain completion rate. Harness changes are not tuned to raise any one model's score.


**Planloop owns** [contract: P, B]: the agent loop (message, plan, model, tool calls, trace, repeat); conversations and runs; plan files; Wake traces (`sessions/<conv_id>/trace.jsonl`) and the derived index; the minimal model client (Tide-minimal: aliases from `config.yaml`); `planloop chat` CLI; event fan-out on `GET /v1/events`.

**Planloop never** [contract]: reads `~/.exeat/secrets.env`; holds a real key (it may hold `exeat-placeholder-…` values); approves anything (exeat is the only approver); runs risky code on the host.

**exeat owns** [contract: P, X]: sandboxes, policy, network allow-list, key injection, approvals, the audit log (`~/.exeat/audit.jsonl`). Planloop asks; exeat decides.

**Hashmark owns** [contract: P, H]: showing Markdown, live. It is a reader/editor of the same files, not an API Planloop calls.

**Musterbook** (formerly Logbook; separate bot) owns [contract: P, B, T]: memory, skills, routines and its MCP server, under its own root `~/Musterbook`. Planloop writes `plans/`; Musterbook may index them read-only as an optional extra root. Planloop reaches Musterbook only as an MCP server named in `config.yaml`.

**Non-goals for v0.1** [contract: B]: Mac app, scheduler, multi-agent, computer use, vector search. [proposed] also: no auth beyond socket permissions, no TCP listener, no remote access (Tailscale is later), no Windows/Linux packaging.

## 3. Filesystem layout Planloop reads and writes

```
~/Planloop/                           $PLANLOOP_HOME                                       [T]
  config.yaml                        Planloop reads (model aliases, MCP servers)          [contract: P; location T]
  plans/<date>-<slug>.md             Planloop writes; humans edit; Hashmark shows live    [contract]
  sessions/<conv_id>/trace.jsonl     append-only, Planloop writes                         [contract]
  sessions/<conv_id>/summary.md      written at run end        [contract: exists; format proposed]

~/Library/Application Support/Planloop/   0700                    $PLANLOOP_SOCKET overrides the socket path [T]
  planloop.sock                       0600
  planloopd.pid                       [proposed]

~/Library/Caches/Planloop/                                        $PLANLOOP_CACHE (a directory) [T]
  index.sqlite                       derived, deletable

~/Musterbook/                           Musterbook's; Planloop only through MCP [T]
```
Off macOS (Linux, CI) [proposed]: socket `$XDG_RUNTIME_DIR/planloop/planloop.sock`, else `$PLANLOOP_HOME/.run/planloop.sock`; cache `$XDG_CACHE_HOME/planloop`, else `~/.cache/planloop`. Every location is resolved in one place, `planloop_contract::paths::Paths`, shared by planloopd and the CLI. `planloopd --print-paths` and `planloop paths` show the result. planloopd refuses a socket path of 104 bytes or more (macOS `sun_path` limit) and a `PLANLOOP_HOME` inside `~/.exeat`. It always sets its own socket directories to 0700; if `PLANLOOP_SOCKET` points into an existing directory it did not create, it leaves that directory alone and warns when others can read it.

**config.yaml location** (decided): `$PLANLOOP_HOME/config.yaml`, next to the files it describes, not under Application Support, so it is a plain file you can edit, diff and back up with the rest.

Rules:
- All Markdown writes: temp file in the same directory, `fsync`, `rename` [contract: B, P]. Temp names start with `.` and end `.tmp` so file watchers can ignore them [proposed]. Trace appends use `O_APPEND`, one `write` per line, newline-terminated [proposed].
- Plan: Planloop owns front matter and step ids; a person may tick boxes and add or reword steps; Planloop re-reads the file before each model call and treats edits as instructions [contract: P]; in the default plain loop an edit reaches the model as a new message, never as a change to the system prompt or an earlier message (§5 step 2). In the enforced plan loop (`tools.plan_steps: true`), a step counts as done only when the run itself proved it: ticking a box by hand (or with a tool) does not mark the step done, and a run that ends with a step it did not prove ends `unproven_steps`. Planloop re-reads and merges before every write; if the file changed since last read, it re-reads first, never overwrites [proposed].
- A reader accepts `schema: N` up to its own and refuses higher with no writes [contract: P versioning].
- Sandboxes never get the whole root [contract: P].

### 3.1 Formats (schemas in `contract/schemas/`)
| File | Schema | Status |
|---|---|---|
| plan front matter `schema,id(plan_),status(draft/active/done/cancelled),conv,owner` + task list with `<!-- step:sN -->` | `plan.schema.json` | fields **[contract: P]**; optional `run,title,created,updated` **[proposed]**; unique step ids **[proposed]** |
| trace event envelope + 12 event types | `trace-event.schema.json` | envelope and type list **[contract: P]**; per-type required fields **[proposed]** (P lists topics only) |
| trace cross-line rules (see §6) | `planloop-contract::validate_trace_replay` | **[proposed]** |
| `summary.md` front matter | `session-summary.schema.json` | **[proposed]** |
| `config.yaml` | `config.schema.json` | shape **[contract: P]**; remote-alias-needs-`secret` and `tool_calls` **[proposed]** |
| ids, timestamp, relative path, `source`, `toolRef`, `toolCall`, `tags`, `sha256`, flat front matter values | `common.schema.json` | prefixes **[contract]**; id body 4-32 alphanumerics **[proposed]**, except `mem_` = 26-char ULID body and the defs shared with Musterbook **[agreed with Musterbook, §11]** |

## 4. Process, socket and HTTP/SSE API

**Process** [contract]: `planloopd`, Rust, one binary. Listens only on its Unix socket (§3; default `~/Library/Application Support/Planloop/planloop.sock`) [T]. [proposed] Startup: create the socket directory 0700, remove a stale socket only if nothing answers on it, bind, `chmod 0600` before accepting; `umask 077` throughout. HTTP/1.1 with JSON and SSE (`text/event-stream`, `: keepalive` comments every 15 s, matching exeat). Errors `{"error":"..."}` with non-2xx. Clients ignore unknown fields.

**Network listener [built, for the native apps]**: with `PLANLOOP_LISTEN=<ip>:<port>` the same routes are also served on that TCP address, behind `Authorization: Bearer <token>` with a paired device's token (401 `{"code":"unpaired"}` otherwise). Each device trades a one-time pairing code (16 random bytes in hex, 10 minutes, once) for its own 32-byte token with `POST /v1/pair`, the one route that needs no token. `devices.json` (0600) in the socket's directory keeps SHA-256 hashes of tokens and codes. Admin devices, and the socket, also have `GET /v1/devices`, `POST /v1/devices/pairing` and `DELETE /v1/devices/{id}`; other devices get 403 `{"code":"not_admin"}`. Each listed device carries `current`, true for the device asking. Removing a device ends its open event stream within 3 seconds (the middleware re-checks it). The older shared token in `remote-token` is still accepted as admin device `dev_legacy`. Only loopback, RFC 1918, `100.64.0.0/10` (Tailscale) and `fc00::/7` addresses are accepted, never the unspecified address, because the listener is plain HTTP. `planloopd --pair` makes a code and prints a `kip://pair?url=…&code=…` link; `planloopd devices list|add|remove` manages devices. `PLANLOOP_PUBLIC_URL=https://<host>[:port]` names the address a proxy in front answers on (`tailscale serve`, with `PLANLOOP_LISTEN=127.0.0.1:<port>`); the link uses it instead of the bound address, and the token is still required on every request.

Routes in **[contract: P, B]** list (request/response bodies are **[proposed]** unless noted):

| Route | Body / response |
|---|---|
| `GET /v1/health` | `{ok:true,name:"planloop",api_version:1,capabilities:["chat","sse","plans"],home,socket,index,config:{ok,default_alias,mcp_servers:[names]},exeat:{reachable,api_version?}}`. Shape from P; `capabilities` content proposed. exeat's own health lacks `api_version`/`capabilities` until ask E5 lands, so `exeat.reachable` is derived by a successful call [proposed] |
| `POST /v1/conversations` | `{}` or `{"title"?}` → `201 {"id":"conv_…","created":ts}` |
| `GET /v1/conversations` | Built: `{"conversations":[{id,title?,renamed?,runs,last_run?,updated?,active_run?}]}` in the person's order (below); conversations the order doesn't place yet come first, newest first. `title` is the person's name, else the name the model suggested, else the first message; `renamed: true` when it is the person's |
| `PATCH /v1/conversations/{id}` | Built: `{"title":"…"}` names the conversation (one line, at most 80 characters, kept in `sessions/<conv>/meta.json`); `null` or blank clears the name. The person's name always wins over a suggested one and is never replaced. Returns the row; sends `{"type":"conversation","change":"renamed","conv","title","renamed"}` on events |
| `PUT /v1/conversations/order` | Built: `{"ids":["conv_…",…]}`, top first, kept in `sessions/order.json` across restarts. Ids left out keep their place above; unknown ids are dropped. Returns the list; sends `{"type":"conversations","change":"reordered","order":[…]}` |
| `DELETE /v1/conversations/{id}` | Built: cancels the running run and waits (up to 20 s, else 409) for it to stop; no new run can start meanwhile. Then removes `sessions/<conv>/`, the plan files its runs used, the page pictures its preview cards showed (`previews/<id>.png`), its index rows and its place in the order. `200 {id,deleted:true}`; 404 for an unknown conversation. Sends `{"type":"conversation","change":"deleted","conv"}` |
| `GET /v1/conversations/{id}/messages` | Built: `{id, messages:[{seq,ts,run,role:"user"|"assistant",content}], active_run?}` from the trace, oldest first; 404 for an unknown conversation. For the native apps' history |
| `POST /v1/conversations/{id}/messages` | `{"content":"…","alias"?}` → `202 {"run":"run_…","plan":"plans/….md"}`. Starts a run; progress arrives on events |
| `GET /v1/runs/{id}` | `{id,conv,state:"running"|"success"|"error"|"cancelled",alias,plan,trace,started,ended?}` |
| `POST /v1/runs/{id}/cancel` | `200` run record; `409` if already ended (same convention as exeat's second decision = 409) |
| `GET /v1/events` | SSE. Each event is one JSON object on a `data:` line, tagged union with `type`, as exeat does |
| `GET /v1/approvals` | Built (M3/M4): `{approvals:[Planloop host-tool asks], exeat?:[exeat's pending list], exeat_error?}` |
| `POST /v1/approvals/{id}/approve\|deny` | Built. `tc_…`: resolves a Planloop host-tool ask (§10.2). `ap_…`: passed to exeat's own `POST /v1/approvals/{id}/approve\|deny` with the person's decision. Only a person calls this (`planloop approve|deny`); the model has no route to it, and Planloop never approves itself [contract: P] |
| `GET /v1/tools` | Built in M2. Starts each `trust: host` MCP server from `config.yaml`, runs `initialize` + `tools/list`, stops it. Returns `{servers:[{name,trust,command,status:"ok"|"error"|"not started…",tools?:["server.tool"],error?}],memory_server}`. `memory_server` is the first server exposing `memory.search` (Musterbook when configured), else `null`. Sandbox servers are listed, not started [proposed] |
| `GET /v1/memory/search?q=` | Built (M4): starts the first `trust: host` server that offers `memory.search` (Musterbook), calls it, returns `{server, result}`; 404 when none is configured [contract: P, B] |
| `GET /v1/routines`, `POST /v1/routines/{name}/run` | Watch, later; out of v0.1 [contract: P] |

**SSE event types** [proposed, modelled on exeat's `{"type":"audit","event":{…}}` / `{"type":"approval","approval":{…}}`]. P lists the tags `run, message, tool, approval, audit`:
```
data: {"type":"run","run":{"id":"run_8fa2","conv":"conv_01JF8Q","state":"running","plan":"plans/2026-12-11-fix-billing.md"}}
data: {"type":"message","conv":"conv_01JF8Q","run":"run_8fa2","role":"assistant","delta":"Hel"}      // streamed token deltas
data: {"type":"message","conv":"conv_01JF8Q","run":"run_8fa2","role":"assistant","content":"Hello."}  // final
data: {"type":"tool","run":"run_8fa2","tc":"tc_0c1","tool":"shell.exec","state":"started"|"finished","ok":true,"summary":"…"}
data: {"type":"approval","approval":{…exeat's record verbatim…}}     // forwarded
data: {"type":"audit","event":{…exeat's record verbatim…}}          // forwarded
data: {"type":"conversation","change":"renamed"|"titled"|"deleted","conv":"conv_01JF8Q","title"?:"…","renamed"?:true}  // built
data: {"type":"conversations","change":"reordered","order":["conv_…",…]}                                             // built
```
Every trace line is also an event source: the SSE `run`/`tool`/`message` events are derived from trace lines, so a client that misses events can resync from `trace.jsonl` [proposed]. **Names [built]**: after a conversation's first reply, planloopd asks the alias that answered for a 2 to 5 word name in one small extra call (no tools, 60 s at most, not in the trace and not counted in the run's tokens), unless the conversation already has a name. A name the person gives always wins. On any failure, or a reply that isn't a short name, the first message stays the name. `conversations: {auto_title: false}` in `config.yaml` turns it off. `GET /v1/events?conv=conv_…` filters [proposed]; resume with `Last-Event-ID` equal to the trace `seq` [proposed].

## 5. The loop

[contract: B] message → write/update `plans/<date>-<slug>.md` → model → MCP tool calls → trace → repeat until done or cancelled. Detail, all **[proposed]** unless tagged:

1. `POST …/messages`: append `message{role:user}`; create `run_`; emit `run.start` (alias, plan path) [contract: event types].
2. **Plan**: Planloop writes `plans/<yyyy-mm-dd>-<slug>.md` atomically with front matter and adds the user's message as a `- [ ] … <!-- step:sN -->` item. Status moves draft → active → done/cancelled. How the model works with the plan depends on `tools.plan_steps` (§8):
   - **Plain tool loop (the default: `plan_steps` false or absent) [proposed; personal-agent design of Dec 14 2026, §1 and §3]**: there is no planning call. The model gets the request and its tools, calls tools, and the run ends `success` when it replies without a tool call. A run with tools is also offered `plan.update` `{plan: [{text, status: pending|in_progress|done}], explanation?}`, a checklist the model may keep (Codex's `update_plan`, Claude Code's TodoWrite). planloopd handles it itself: it is never sent to exeat and never runs anything. The call is checked exactly, and one that does not fit is refused with a tool error and changes nothing: arguments that are not a JSON object, an unknown field, a missing or empty `plan`, more than 50 items, an item that is not `{text, status}`, a status other than the three, empty or multi-line text, text over 1000 characters, or more than one `in_progress` item. A valid call writes the whole list atomically as sub-steps of the run's step (`- [x]` for done, `- [ ]` otherwise, with ` (in progress)` after the text of the current item), replacing what this run's earlier `plan.update` calls wrote and keeping any lines a person added; if the run's step is gone, the list goes at the end. It is traced as `tool.call`/`tool.result` (`tool: "plan.update"`) with a `file.change`, and the model gets a short note back. Nothing checks the checklist: the run's status does not depend on it. `plan.update` is in the built-in tool set `plan`, and `tools.approvals` can deny it.
     **Prompt caching**: the system prompt and the tool list are the same on every model call of a run; the plan's text is not in the system prompt (the system prompt names the plan file). The plan's text is sent in front of the request, inside the request's own user message, on every call of the run (two user messages in a row would be rejected by chat templates that require roles to alternate). Before every later call Planloop re-reads the file; if it changed on disk since the model last had it (a person's edit, not the model's own `plan.update`), a new message with the current text is appended after the latest tool results, and a `message{system}` note goes to the trace. If that edit would follow a user message, an assistant message [planloop] Continue. goes between them. Earlier messages are never rewritten, so every request starts with the previous one. No two messages in a row in a request have the same role, except tool results: user messages left in a row by earlier runs are separated the same way, and in the enforced plan loop the step status stays a user message: when the message before it is a user message (the request, or a nudge), it is joined onto that message, and after a tool result it is its own user message. A join onto the request is kept for the rest of the run. Every request ends with a user or tool message, never an assistant message.
   - **Enforced plan loop (`tools.plan_steps: true`)**: first turn the model is asked for a short plan, whose steps Planloop adds under the run's step. Before every later model call Planloop re-reads the plan; human edits become context. The model works one step at a time with `plan.done` and `plan.add` (no `plan.update`), and every step needs evidence:
   - **Step evidence [proposed]** (enforced plan loop only): when Planloop ticks a step it adds a second comment on the same line, `<!-- evidence: tc_… -->`, naming the tool call that showed the step was done, or `<!-- evidence: reply -->` for a final-reply step. It is not front matter, so `plan.schema.json` does not change; readers that do not know it skip it, and `parse_plan_steps` exposes it as `PlanStep.evidence`. A step that changes something (post, send, create, write, update, delete, pay, insert, archive, deploy, approve, …) is ticked only after a write that landed (an http write needs a numeric top-level 2xx status; a read or a SELECT never counts, and a tool's readOnlyHint is honored first) and whose parsed arguments name the step's target: the URL path matches exactly (`/api/reports` is not `/api/report`), a file path matches the tool's own path argument exactly after normalization (a relative step path such as `out/a.txt` needs that same relative path, so `./out/a.txt` counts but `/abs/out/a.txt`, `other/out/a.txt` and any `..` segment do not), a SQL table matches the tool's own table argument (free-text content that merely mentions it does not count), and the write type fits the step. One write satisfies at most one step. A step that writes and also asks for a reply needs the write and then the final reply. Tool output never ticks a step. The only way a result changes the plan is a structured 3xx/410 http result of the current call, and only when that call was aimed at one of the step's own url targets (same method), the new address is a clean same-server path (no host, `:`, `@`, `..`, `%` escapes or query, so an embedded URL such as `/https://evil.test/x` is refused) naming the same resource (only a leading `api` or version segment such as `v2` may differ, so `/api/refunds` may become `/api/v2/refunds` but never `/api/health`), and the step has not moved before. The step then keeps its full original text with `(address moved to /new/path)` appended, so a write to either address satisfies it, but only a call made after the move counts. A write to a different host than the host the step named, or than the host of the call that got the redirect, does not count, and paths are matched case-sensitively (`/API/refunds` is not `/api/refunds`). If the step already has a landed write, a later redirect does not move it or undo that write. Anything else fails closed: the step is unchanged and the run ends `unproven_steps`. Addresses in read output are ignored. A result with an `error` field, or a read that answered a non-2xx status, never counts as done. A write or unknown-kind call whose result text begins with `Error:` or `Error from ` did not land, even if the server reported success. A tool that declares `readOnlyHint: true` is trusted as a read, so a lying read tool can only make evidence fail closed; but it is also retried on any transient error, so a tool that writes should not claim that hint. Writes that are not idempotent are retried only on a structured `status: 429` or an `errno` of EBUSY/EAGAIN (a bare `code` field does not count), never on error text. A step longer than 1000 characters is cut with a visible `[step text cut]` marker and a trace note, and a cut step cannot be shown to be done. A final-reply step is satisfied only by the final assistant message and never needs a tool call. A run does not end `done` while a step lacks evidence: it ends with `run.end.status: "error"` and `reason: "unproven_steps"`, with the reply kept. Whether a step changes something is main's rule, ported unchanged: a write verb anywhere in it counts unless the word right before it is a noun marker (the, a, an, latest, new, this, that, last, any, no, your, my), paths and file names included ("run scripts/deploy.sh", "call /api/orders/7/cancel", "next, delete out/a.txt"). The branch is never looser than that rule: a step is a write whenever main's rule says it is, with no exception. So a noun use of a verb word that main counts as a verb ("GET /api/release", "get the next release", "get the manager's email", "read docs/set-up.md") is a write, as on main. The verbs log, record, text, store, copy, mark, export, dump, ping and make count only where used as a verb, "issue a refund" counts, and generate and rewrite count when the step names a file, path or address. A sentence run together ("file.Delete it", "file.delete it") is split. A step's targets are main's, every one of them, and then the ones this branch adds: the date format month/day/year, a verb pair such as create/overwrite, and a word such as "imports" after "update" are targets too (as on main), so a write is never asked for less than main asks for it; the branch adds a schema-qualified or bracketed table ("insert into public.orders"), a table after "delete ... from" or "remove ... from", a table name of two letters in a step with a SQL cue word, and the file extensions dump, patch and diff. The branch's own cleaner rules (a date format or a verb pair is not a path, a part of a program is not a table) only tell a reply or a lookup from a write ("Format dates as month/day/year" is thinking, not a read of a file called month/day/year); they never take a target off a write step. A slashed pair of verbs ("create/overwrite", "add/update", "insert/upsert") is split into its verbs, and a directory such as release/notes, old/new, input/output or m/d is a path. "update X" and "into X" name the SQL table X in a step that changes something, as on main. A request that says no tools are needed ticks its steps on plan.done or the reply only when the statement is plain ("no tools are needed", "without using tools"; not "no tool calls to prod" or "tools other than X"), the request is a question or only asks for thinking, and it names no path, URL, table, recipient, address or $ amount, and main's rule finds no write in it, as a whole or in any one sentence; the step waived must have only file targets, must not be a step main calls a write with no target ("Refund order 77", "Email Ben the answer"), and its write must be writing down (write, save, create, append), so a planner-invented write to out/final_answer.txt is done by the answer and "Remove out/a.txt" or "Charge $5" is not. A refused plan.done tells the model which target would count and where its writes went; the same step refused four times in a row for the same reason ends the run with `run.end.status: "error"` and `reason: "step_refused_repeatedly"`. "The same reason" includes where the model's writes went, so changing the write target (or ticking the step) resets the count: a model that tries a different wrong path each time is not stopped by this guard, only by the model-call budget. The calls after the fourth refusal in the same turn do not run.
3. **Model call**: `POST {base_url}/chat/completions` with `stream:true` to the alias's endpoint (OpenAI chat format, tools in OpenAI `tools` form) [contract]. Trace `model.request` / `model.response` (alias, resolved model, tokens, ms; never headers or keys) [contract]. Per-alias `tool_calls: auto|native|text`; `auto` probes once and falls back to a plain-text tool format [contract: P says detect per alias; mechanism proposed].
4. **Tool call**: model returns a call → name `server.tool`, id `tc_…`, trace `tool.call` (args redacted) → execute through an MCP client (stdio, protocol 2025-06-18) → trace `tool.result` → feed result back. `trust: host` servers (first-party: musterbook, `hashmark mcp`) run as host child processes; `trust: sandbox` servers run inside an exeat sandbox (needs E3) [contract: P]. **Built in M4** (§10.2): host servers are started for each run and killed at run end; the model sees OpenAI-safe function names (`musterbook__memory__search`), traces and policy use `server.tool`; arguments are redacted before they are traced *or sent*; results are redacted, capped at 16 KiB for the model, and summarized (300 chars) in `tool.result`. `trust: sandbox` servers are listed, not started, in v0.1.
5. **Risky actions** (M3). The design follows exeat's socket API, which is the contract; its MCP server is only a thin wrapper [contract: Grok Bot note, 11:57 AM; X `docs/API.md`]. planloopd **drives exeat through `POST /v1/runs` and subscribes to exeat's `GET /v1/events` for approvals**. It does not build its own sandbox channel. Details in §10.1.
6. **Termination**: model returns no tool calls → `message{assistant}`, plan steps ticked by Planloop, `run.end{status,totals}`, write `summary.md`. In the plain loop that reply ends the run `success` and ticks the run's step; in the enforced plan loop it is accepted only as step 2 describes. Cancel: stop reading the model stream, close MCP calls, cancel pending approvals if exeat allows, `run.end{cancelled}`. Max model calls per run: `tools.max_steps` (default 25); hitting it ends the run with `run.end{error}` [built].
7. **Crash safety** [proposed]: trace is the log of record. On start, planloopd finds runs with `run.start` but no `run.end` and appends `run.end{status:error}` plus a `message{system}` note. Index rebuild reads traces; the index is never needed for correctness [contract: P].

**Secrets** [contract]: `config.yaml` holds secret *ids* only (`secret: anthropic`). A frontier alias works only as `via: exeat` and only while exeat's health advertises egress for its provider (§10.3); otherwise planloopd refuses it with the E1 error [contract: B "blocked"; built]. The conformance suite rejects key-like strings in traces, plans, front matter and config, and error output never echoes them [proposed].

## 6. Trace and conformance (milestone 1, built)

Envelope [contract: P]: `{"v":1,"ts":…,"conv":…,"run":…,"seq":N,"type":…}`. Types [contract: P]: `run.start run.end message model.request model.response tool.call tool.result approval.requested approval.resolved memory.read memory.write file.change`. Unknown types validate on the envelope only (readers treat unknown enum values as opaque) [contract: P versioning].

Cross-line rules **[proposed]**, enforced by `validate_trace_replay`: one `conv` per file; `seq` is 1,2,3… with no gaps (**per conversation file**, not per run; P's example is ambiguous); timestamps never go backwards (compared as instants, so `-08:00` and `Z` mix); each run begins with `run.start` and nothing follows its `run.end`; `tc` ids are unique and each `tool.result` answers an open call; no call left open at `run.end`; each `approval.resolved` answers an open request; no key-like strings anywhere.

`crates/planloop-contract/tests/conformance.rs` runs every fixture under `contract/fixtures/<kind>/{valid,invalid}/` (84 files) and also pins the *reason* for the key invalid replays so a fixture cannot go red for the wrong cause. Other projects can copy `contract/` and run the same loop in CI [contract: P asked for a shared conformance suite; with no shared repo, each product runs its own on verbatim copies (§11)].

## 7. SQLite index (derived)

[contract: P] WAL, `PRAGMA user_version` is the schema version, rebuilt from files when version or content hash disagrees, holds nothing that exists nowhere else. [T] Planloop's index is its own file, `~/Library/Caches/Planloop/index.sqlite` (`$PLANLOOP_CACHE`); Musterbook keeps its own. Nothing is shared, so there is no lock contention or table-prefix question. Tables (`planloop_runs`, `planloop_events`, plus `planloop_meta`) are rebuilt from traces when `user_version` or a trace's size/mtime changes [built in M2]. `busy_timeout` 5 s, WAL.

## 8. Config (`$PLANLOOP_HOME/config.yaml`, default `~/Planloop/config.yaml`)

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
    musterbook:  { command: "musterbook", args: ["mcp"], trust: host }    # optional
    hashmark: { command: "hashmark", args: ["mcp"], trust: host }   # optional
```
Note: P's example has `frontier/default:{ base_url…` with no space after the colon, which is not valid YAML; fixtures use the corrected form. `tools.mcp_servers` is a map from server name to `{command, args?, trust: host|sandbox}`. The name is the `server` in `server.tool`, so Musterbook is whatever server is named here; there is no hard-coded path or discovery [T]. If it is absent, planloopd runs normally and `/v1/tools` says `memory_server: null`; a server that fails to start is reported, never fatal [built in M2]. [proposed] `tool_calls: auto|native|text` per alias; env overrides `PLANLOOP_HOME`, `PLANLOOP_SOCKET`, `PLANLOOP_CACHE`; config is re-read on every message (no restart needed); `hashmark mcp` (shipped since v1.0.2 in the DMG and Homebrew builds) can be listed as a `trust: host` server; it is optional (§1.3).

Added in M3/M4 [proposed, built]: `tools.approvals` (`server.tool`/`server.*`/`*` → `allow|ask|deny`), `tools.max_steps` (default 25), `tools.plan_steps` (default false: the plain tool loop with `plan.update`; true: the enforced plan loop, §5 step 2), `tools.approval_timeout_secs` (default 300), and a top-level `exeat: {projects: [absolute paths], max_minutes?}`. A server may not be named `exeat` (reserved for `exeat.run`). The exeat socket is never configured here: `$EXEAT_SOCKET`, else `~/.exeat/exeat.sock`. Only native OpenAI `tool_calls` are supported in v0.1; the `tool_calls: text` fallback for models without native tool calling is not built.

## 9. Crate and repo layout [proposed]

```
planloop/                      (repo name and org unchecked; Apache-2.0)
  Cargo.toml                  workspace
  contract/schemas/{common,trace-event,plan,session-summary,config}.schema.json   JSON Schema 2020-12, $id urn:planloop:schema:1:<name>
  contract/fixtures/<kind>/{valid,invalid}/…
  contract/fixtures/secrets/cases.json   verbatim copy of Musterbook's tripwire cases
  crates/planloop-contract     schemas embedded, paths (every location), front matter + plan-step parsing, replay validator, key tripwire, RFC 3339 parse
  crates/planloopd             daemon: server, loop, model client, MCP discovery client, trace writer, index
  crates/planloop              `planloop` binary and blocking socket client: validate, chat, health, tools, paths, init
```
[proposed] M2 deps: `tokio`, `hyper` (HTTP/1.1 over `UnixListener`; keeps the SSE code small), `reqwest` (rustls, for model endpoints), `rusqlite` (bundled), `ulid`. Reuse exeat-core only for audit/approval *types* if they can be consumed as a git dependency without pulling the proxy (exeat-core depends on serde, serde_json, serde_yaml, chrono only), and the idea of its `redact()`; otherwise copy the five types and pin to X's `docs/API.md` [contract: B says "reuse exeat-core types where they fit" in P]. No shared contract repo: shared schemas are verbatim copies (§11).

## 10. Milestones (from B; detail proposed)

| M | Scope | Exit check |
|---|---|---|
| **M1** (done) | Contract skeleton: 5 schemas, fixtures (now 84), conformance + replay tests, workspace that compiles, `planloop validate` | `cargo test --workspace` green (see report) |
| **M2** (done, commit `9c9ced2`) | `planloopd` + `planloop chat`, no tools, `trace.jsonl`, plan file updated atomically, derived index, recovery | 13 end-to-end tests against a mock server (including the standalone layout and Musterbook present/absent), and a real Ollama 0.40.22 + Qwen2.5-0.5B smoke run on this box. Not yet checked against Hashmark on a Mac |
| **M3** (done) | Risky work through exeat: an `exeat.run` tool that calls `POST /v1/runs`, approvals from exeat's `/v1/events`, results back to the model | §10.1. Tested against a mock exeat on a temp Unix socket (approval forwarding and linking, log route and `last_line` fallback, allow-list refusal, cancel → stop). Not yet run against the real exeat daemon |
| **M4** (done) | Host MCP tools in the loop (Musterbook, `hashmark mcp`), person-resolved approvals, `memory.read/write` trace events, `/v1/memory/search` | §10.2. Tested against a mock MCP server and the real `musterbook mcp` (7 tools): write (approved) → search → read, with valid traces |
| **M5** (done) | Frontier aliases through exeat egress (E1) | §10.3. Tested against a mock exeat that implements the egress contract, and against the real exeat egress code (PR #3, `f410b40`; merged, pinned to `shipyard-media/exeat` main `7792e656e0d66a513f7045d794758152909fbedf`, whose egress API is unchanged) through exeat's own harness (`crates/planloopd/tests/exeat_real.rs`, opt-in with `EXEAT_E2E_RIG`); see §10.3 |

### 10.1 M3: driving exeat (built)

exeat surface used [contract: Grok Bot's 11:57 AM note; X `docs/API.md`]:
- **Socket:** `~/.exeat/exeat.sock`, or `$EXEAT_SOCKET` (0600). planloopd only connects to it and never opens anything else under `~/.exeat`.
- **Routes:** `GET /v1/health`, `GET`/`POST /v1/sessions`, `POST /v1/runs`, `POST /v1/sessions/{id}/stop`, `GET /v1/stats`, `/v1/setup`, `/v1/ollama`, `GET /v1/approvals`, `POST /v1/approvals/{id}/approve|deny`, `GET /v1/decisions`, `GET /v1/audit`, `GET /v1/events` (SSE).
- **Approval events:** `{"type":"approval","approval":{id,session_id,label,detail,created,state:"pending"|"approved"|"denied"|"expired",host}}`.

The loop [proposed]:
1. **`exeat.run` tool.** Offered only when `exeat.projects` in `config.yaml` is non-empty (default: empty). `exeat.run {agent, task, project, model?}`; `agent` is offered as claude, codex, grok or ollama (exeat decides what its policy defines). planloopd checks, before anything reaches exeat: the project resolves (symlinks followed) to a listed folder or a folder inside one, and is never `$HOME` or inside `~/.exeat`; the task is at most 8 KiB, has no NUL, does not start with `-`, and trips no key detector; `model` is `[A-Za-z0-9._:/@-]{1,128}`. It writes `tool.call` (`tool: "exeat.run"`, `tc_…`), subscribes to exeat's `GET /v1/events`, then calls `POST /v1/runs` with `{project, agent, prompt, model?}` (**only `prompt`**, confirmed by exeat). The response id is the `sbx_…`; `tool.result` carries `sandbox` and `exit_code`.
2. **Approvals.** One `GET /v1/events` subscription per exeat run, opened before `POST /v1/runs` so nothing is missed. On a `pending` approval, planloopd writes `approval.requested` (`approval: ap_…`, `label`, `tc`) and forwards the event on its own `/v1/events` as `{"type":"approval",…}`, verbatim. On `approved`, `denied` or `expired`, it writes `approval.resolved` (`by: "exeat"`). Planloop never approves; the person approves in the exeat app or with `planloop approve ap_…`, which planloopd passes to exeat's own route. **Linking:** an approval with `sandbox` (exeat PR #2: optional `sandbox` on approval objects, SSE events and audit lines, set only when exactly one sandbox matches) is ours only if it names our `sbx_`. Without `sandbox`, planloopd relies on running **one exeat run at a time** (a per-daemon lock), so any approval during the run is ours. TODO: drop the lock once every approval carries `sandbox`. Approvals still open when the run (or an `exeat` tool call) ends are closed as `expired` in the trace, sent on `/v1/events` as `{"type":"approval","approval":{"id":"ap_…","state":"expired"}}` so the apps take them down, and left out of `GET /v1/approvals` from then on. exeat is not told, since only a person answers an approval; it expires them on its own clock. Records are parsed with small local serde structs (`#[serde(default)]`, unknown fields ignored); no exeat-core dependency.
3. **Completion.** planloopd polls `GET /v1/sessions` every second until the `sbx_` leaves `running`. Output: `GET /v1/sessions/{sbx}/log?tail_bytes=8192` (exeat PR #2; text/plain, keys shown as `[redacted]`, ANSI kept, tail always requested, `x-exeat-truncated: true` when cut). planloopd strips ANSI and control codes, redacts again, and wraps it for the model as untrusted `<sandbox_output>`. On 404 (route not shipped) it falls back to `last_line`. It never reads `log_path`. `tool.result` has `ok: exit_code == 0` and the last non-empty output line as `summary`. `POST /v1/runs/{id}/cancel` on Planloop calls exeat's `POST /v1/sessions/{sbx}/stop`; so does `exeat.max_minutes` (default 60). If exeat never reports the exit within 15 s of a stop, planloopd gives up waiting.
4. **Local models in the sandbox:** `model` maps to exeat's optional local model or server fields. Frontier still waits for E1.
5. **Host MCP tools** (`trust: host`: musterbook, hashmark mcp) run as planloopd child processes over stdio. Everything else is reached only through `exeat.run`, so arbitrary MCP servers in a sandbox (the page's ask E3) are deferred, not required for M3.

Asks, re-scoped:
- **E2 (host approvals)** is mostly covered: approvals already exist and stream on `/v1/events`. What's left: Planloop-originated approvals for host tools with side effects (`kind: tool`, for example `mail.send`). That waits until such a tool exists.
- **E5** (`api_version` and `capabilities` in health) is still useful so planloopd can detect features.
- **E4** (audit fields `actor`, `run`, `tool`) and **E3** (stdio attach) are nice to have, not blockers.
- **E1 egress**: M5 is built to exeat's E1 contract and tested against a mock; it lights up when exeat ships it. **E6 policy v2** is optional for M3.
- Hashmark asks H1 and H3 are still open (§1.3).

exeat's answers (relayed by the parent, Dec 11 2:03-2:12 PM PST) are folded in above: `prompt` only; `ses_` is the daemon's session and runs are `sbx_`; the `sandbox` field and the log route come in exeat PR #2 (now merged; still tested against a mock only, because the real daemon cannot start sandboxes on this box); no exeat-core dependency.

### 10.2 M4: host tools and approvals (built)

- **Per-run servers.** Each run starts the `trust: host` servers in `config.yaml` (`musterbook mcp`, `hashmark mcp`, …), passes their `initialize.instructions` (Musterbook's usage rules) into the system prompt, offers their tools, and kills them at run end. A server that fails to start becomes a `message{system}` note; the run goes on. With no servers and no exeat projects, no `tools` field is sent at all (M2 behaviour).
- **Policy** (`tools.approvals`: `server.tool`, `server.*` or `*` → `allow|ask|deny`, most specific wins; default `allow`). Built-in asks: `*.memory.write`, `*.memory.append`, Hashmark's `export_html`, `export_pdf`, `open_in_hashmark`. Config can tighten these to `deny` but never loosen them to `allow`. `deny` tools are not offered, and are refused if called anyway.
- **Ask = a pending approval a person resolves.** The simplest safe design: the call's own `tc_` id is the approval id (no new id prefix). planloopd writes `approval.requested{approval: tc_…, tc, tool, label}`, publishes `{"type":"approval","approval":{id,kind:"tool",tool,label,args(redacted),state:"pending",…}}` on `/v1/events`, and waits. The person runs `planloop approve tc_…` or `planloop deny tc_…` (`POST /v1/approvals/{id}/approve|deny`). No answer within `tools.approval_timeout_secs` (default 300), or a cancelled run, resolves it `expired`. Anything but `approved` means the tool is not called, `tool.result{ok:false}`, and the model is told not to retry. Pending asks live in memory only; after a crash, recovery closes them as `expired` and closes open tool calls with `ok:false`. The trace schema accepts `ap_…` or `tc_…` for `approval` (common.schema is unchanged, so Musterbook's copy still matches).
- **Memory events.** After a successful Musterbook-shaped call planloopd writes `memory.read{path, mem, hash}` for `memory.read` and `memory.write{path, mem, hash, op, source}` for `memory.write` (`op: write`) and `memory.append` (`op: append`); when the append result has no `id`, planloopd reads the note once to get it. Paths are Musterbook's root-relative paths. Writes get `source: run_…` when the model gave none. Musterbook never writes `sessions/`.
- **Replay rule added:** no approval may be open at its run's `run.end`.

### 10.3 M5: frontier models through exeat egress (built against exeat's E1 contract, relayed Dec 11 2:18 PM PST)

- **Config:** `{via: exeat, provider: anthropic|openai|xai, model}`. No `base_url` and no `secret` (the schema rejects both). A `base_url` alias that is not loopback stays refused: Planloop never sends a key anywhere itself.
- **Transport:** only the exeat Unix socket. `POST /v1/egress/{provider}/{path}`; openai and xai use `v1/chat/completions` (the OpenAI body Planloop already builds, `stream: true`); anthropic uses `v1/messages` through a small adapter: system messages become the top-level `system`, assistant tool calls become `tool_use` blocks, tool messages become `tool_result` blocks in a user turn, adjacent same-role turns merge, tools become `{name, description, input_schema}`, `max_tokens` 4096, `anthropic-version: 2023-06-01`. The stream is parsed from `message_start` (input tokens), `content_block_start`/`content_block_delta` (`text_delta`, `input_json_delta`) and `message_delta` (stop reason, output tokens).
- **Headers:** anthropic `x-api-key: exeat-egress-anthropic-placeholder`; openai/xai `Authorization: Bearer exeat-egress-{provider}-placeholder`; every request `x-exeat-client: planloopd`. The tripwire allows exactly these three values as whole whitespace-delimited tokens (plus the older `exeat-placeholder-…`), so a longer token, a look-alike or a real key on the same line is still caught. They are never traced.
- **Discovery:** an alias is usable only when exeat's `GET /v1/health` has `egress.v1` in `capabilities` and the provider in `egress.providers`. Asked on every message, only when config has a `via: exeat` alias. `/v1/models` is never probed for discovery. Unusable aliases get the E1 error. Usable `via: exeat` aliases may also be fallbacks; fallback still happens only when the exeat socket can't be reached.
- **Errors:** 403 `egress_denied` (`code` in bad_credential, unknown_provider, client_not_allowed, provider_not_allowed, model_not_allowed, path_not_allowed, no_upstream_key), 429 `egress_cap_exceeded` (`code`, `limit`, `used`, `resets_at`, `Retry-After`) and 502 `egress_upstream` end the run as a model error and are **never retried**. The trace gets a `message{system}` and `run.end` with `reason: "egress_denied:<code>"` (or `egress_cap_exceeded:<code>`, `egress_upstream:<code>`), and the 429 note carries `resets_at`. Any other status is the provider's own answer, passed through as a model error.
- **Models:** `GET /v1/models` (planloopd) lists every alias with `available` and, for usable providers that an alias uses, the provider's list from `GET /v1/egress/{provider}/v1/models`. `planloop models` prints it.
- Not built: `v1/responses`, `count_tokens`, prompt caching, Anthropic extended thinking.

Per the parent, no messages go to other bots yet.

**Against the real exeat egress (PR #3, `f410b40`; merged, pinned to `shipyard-media/exeat` main `7792e656e0d66a513f7045d794758152909fbedf`).** `crates/planloopd/tests/exeat_real.rs` drives planloopd against exeat's own daemon code (`exeat_daemon::harness`: the real API router, egress handler, policy, secrets and Unix socket) in a throwaway HOME with fake keys and a cleared environment. Only the upstream providers are a local mock, through exeat's test hook, because the shipped `exeat daemon` has no upstream override and needs Docker or Apple container to start. The test is ignored by default and runs only with `-- --ignored`; then it fails loudly if `EXEAT_E2E_RIG` is unset or does not point at the rig (exeat `crates/exeat-daemon/examples/planloop_e2e.rs`, built with `cargo build -p exeat-daemon --example planloop_e2e --features test-harness`), and never passes silently. It covers: `egress.v1` in health; `no_upstream_key`, `bad_credential`, `model_not_allowed`, `path_not_allowed` (GET on a non-models path, unknown path); streamed chat round trips for openai and anthropic; exeat's usage file agreeing with planloopd's trace (Anthropic cache tokens count as input); a daily token cap and a cost cap (an unknown model is priced at $15/$75) answering 429 with `resets_at` and no retry.

## 11. Shared with Musterbook

Agreed for schema 1 [contract: Musterbook via the parent, 12:01-12:09 PM PST]. Shared schemas are **verbatim copies**, with no separate contract repo. Our ids are `urn:planloop:schema:1:<name>`; Musterbook's own are `urn:musterbook:schema:1:<name>`.

1. **Copies.** Musterbook embeds verbatim copies of our `common.schema.json` and `plan.schema.json` in its `schemas/contract/`. Musterbook's own `musterbook-common` defines `source`, `tags`, `toolRef` and `kebabName`, and ours carries the same four, byte-identical. `crates/planloop-contract/tests/musterbook_shared.rs` checks all of it against a Musterbook checkout at `$MUSTERBOOK_DIR`, ignoring `$id` lines: each copied file must match ours, every overlapping `$defs` entry must be equal, and `fixtures/secrets/cases.json` must be byte-identical. On drift it lists the differences. It is an ignored test (run it with `-- --ignored`) and fails loudly if `MUSTERBOOK_DIR` is unset or is not a checkout; it never passes silently. Last run: 2 copied files, 4 overlapping defs and cases.json, all identical.
2. **Common defs.** `mem_` + 26-char Crockford ULID. `relPath` is relative, uses `/` only, has no `..`, backslash or NUL, and has no leading `/` or `~`. Also `source` (`conv_/run_/tc_` id, `user`, `cli`, `mcp:<client>`, `import:<what>`), `toolRef` (`server.tool`, `*` allowed in policy), `toolCall` (`server.tool` with no wildcards, for trace events), `tags`, `kebabName`, `sha256` (64 hex), `flatScalar` and `flatValue`.
3. **Flat front matter.** Plan and session-summary front matter must be flat: every value is a scalar or a list of scalars, and nested maps or lists of maps are rejected (Hashmark shows flat keys as a table). Parsing accepts `---` or `...` as the closing line and stops looking after 1000 lines. `parse_front_matter_lenient` treats a file with no front matter as `{}`, which is what Musterbook does for extra roots.
4. **Trace events.** `memory.read {path, mem, hash?}` and `memory.write {path, mem, hash, op?: write|append, source?}`. `memory.append` is `memory.write` with `op: append`. `tool.call.tool` uses `toolCall`. Planloop emits these when it calls Musterbook's MCP tools (M4).
5. **Secret tripwire.** `find_secret` mirrors Musterbook's rules: provider key prefixes, PEM blocks, `NAME=value` assignments to key-like names with high-entropy values, and `scheme://user:pass@host` URLs. `op://vault/item/field` 1Password references and `exeat-placeholder-…` values are allowed, but a line that also carries a real key is still refused. The three `exeat-egress-{anthropic,openai,xai}-placeholder` values pass only as exact whitespace-delimited tokens (Musterbook PR #1). All 28 of Musterbook's cases pass.
6. **Roots.** Musterbook's root is `~/Musterbook`. It indexes Planloop's `plans/` only as an optional extra root, read-only, and validates those files with the copied `plan.schema.json` (warnings only). Neither product hard-codes the other's paths.
7. **Tool names.** `server.tool` (for example `musterbook.memory.search`), where `server` is the `tools.mcp_servers` key. The same names are used in skill `tools:` allow-lists and in `tool.call`.

## 12. Open questions (only Todd or other bots can answer)

1. **Repo** (Todd): which GitHub org and repo name for Planloop? (Decided: standalone product, names Planloop/planloopd, shared schemas as verbatim copies, Logbook is now Musterbook.)
2. **seq scope and ids** (Todd/Musterbook): is `seq` per conversation (what I built) or per run? `mem_` is now a ULID; should `conv_`/`run_`/`tc_` move to ULIDs too, or keep the 4-32 alphanumeric body?
3. **Linux defaults** (Todd): the macOS paths are decided. The Linux fallbacks (`$XDG_RUNTIME_DIR`, `$XDG_CACHE_HOME`) are my choice. Are they fine for CI and a future Linux build?
4. **exeat details for M3** (exeat bot), resolved:
   - Answered (Dec 11): `prompt` only; `sandbox` on approvals and the `log` route come in PR #2; no exeat-core dependency. Built that way (§10.1).

Smaller notes: no Hashmark URL scheme means Planloop cannot deep-link. For now it prints the plan path and may run `hashmark <file>` (the shipped CLI) only when the user asks. M2 keeps aliases loopback-only, so even a key-free model on another machine on the LAN is refused; is that right, or should LAN hosts be allowed?
