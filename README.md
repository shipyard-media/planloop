# Skipper

A small agent loop and its local daemon, `skipperd`, for a Mac mini or Mac Studio. It runs on local models (Ollama, mlx_lm.server or LM Studio) and writes everything it does to plain files under `~/Skipper`. It stands alone: exeat (risky work), Hashmark (reading the files) and Musterbook (memory) are optional neighbours, never requirements.

Status: v0.1 (milestones 1 to 4). Chat, plans and traces work end to end; the model can call MCP tools such as Musterbook's memory, with memory writes waiting for your approval; and it can hand coding work to exeat, which runs it in a sandbox. Frontier models (Anthropic, OpenAI, xAI) work through exeat's egress, which holds the keys (M5; tested against the real exeat egress code, pinned to `shipyard-media/exeat` main `bf6de4d`). See [SPEC.md](SPEC.md).

"Skipper" is a working name. Nothing here is published.

## What it does

- `skipperd` listens on `~/Library/Application Support/Skipper/skipper.sock` (directory 0700, socket 0600). It speaks HTTP/1.1 with JSON and Server-Sent Events, following exeat's API conventions: errors are `{"error":"..."}`.
- Every message starts a run:
  1. Skipper adds a step to the conversation's plan, `plans/<date>-<slug>.md`, by writing a temp file and renaming it.
  2. It re-reads the plan just before the model call, so anything you edit in Hashmark counts.
  3. It streams the reply from the model alias you picked, offering the run's tools.
  4. When the model calls a tool, Skipper checks the approval policy, calls it, and feeds the result back, up to `tools.max_steps` model calls (25).
  5. It appends each step to `sessions/<conv_id>/trace.jsonl`, then ticks the plan step.
- The index, `~/Library/Caches/Skipper/index.sqlite`, is derived from the traces. You can delete it at any time; it is rebuilt on start. If `skipperd` dies mid-run, the next start closes that run with `run.end` `error`.
- Skipper never runs code on your Mac itself. Code runs only through `exeat.run`, inside exeat's sandbox, and only on project folders you list.
- Skipper holds no keys. Under `~/.exeat` it only connects to `exeat.sock`; it never opens `secrets.env` or a session's log file. Local aliases get no `Authorization` header, and the HTTP client has no TLS, so they can only reach `http://127.0.0.1`. Frontier models go only through exeat (below); an alias with a remote `base_url` is always refused.
- Anything that looks like a key is replaced with `[redacted]` before it reaches the trace, the plan or the model.

## Build

```sh
cargo build --release      # Rust 1.85+; produces target/release/skipperd and target/release/skipper
cargo test --workspace     # contract fixtures plus end-to-end tests against mock model, MCP and exeat servers,
                           # and the real Musterbook when ../musterbook is built (or MUSTERBOOK_BIN is set)
```

## Run it on your Mac

```sh
export PATH="$PWD/target/release:$PATH"
skipper init               # writes ~/Skipper/config.yaml with three local aliases
skipperd &                 # or run it in its own terminal tab
skipper chat "Plan a Saturday surf session at the pier"
skipper chat               # prompt loop; /exit to quit
```

`skipper chat` prints the conversation id and the plan path. Open the plan in Hashmark (`hashmark ~/Skipper/plans/<file>.md`) and keep it open while you chat. Hashmark watches the file and its folder, so every temp-then-rename write shows up live. The `<!-- step:sN -->` markers never show.

Continue a conversation with `skipper chat --conv conv_…`, pick a model with `--alias local/fast`, and cancel a run with `skipper cancel run_…`.

### Ollama (port 11434)

```sh
ollama serve                         # the menu-bar app already does this
ollama pull qwen2.5-coder:7b
```
`local/coder` in `config.yaml` points at `http://127.0.0.1:11434/v1`. Set `model:` to any name `ollama list` shows.

### mlx_lm.server (port 8080)

```sh
pip install mlx-lm
mlx_lm.server --model mlx-community/Qwen2.5-7B-Instruct-4bit --port 8080
skipper chat --alias local/fast "hello"
```
mlx_lm.server has no authentication and is not meant for production, so keep it on 127.0.0.1, which is its default.

### LM Studio (port 1234)

In LM Studio, open the Developer tab, load a model and start the server on port 1234. Put the model id it shows in `local/chat`, then:
```sh
skipper chat --alias local/chat "hello"
```

### config.yaml

```yaml
schema: 1
models:
  default: local/coder
  aliases:
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    local/fast:  { base_url: "http://127.0.0.1:8080/v1",  model: "mlx-community/Qwen2.5-7B-Instruct-4bit" }
    local/chat:  { base_url: "http://127.0.0.1:1234/v1",  model: "qwen2.5-7b-instruct" }
  fallback: [local/coder]   # tried in order when the chosen alias can't be reached
tools:
  mcp_servers:             # optional; started by skipperd over stdio for each run
    musterbook:  { command: "musterbook", args: ["mcp"], trust: host }
    hashmark: { command: "hashmark", args: ["mcp"], trust: host }   # DMG/Homebrew Hashmark 1.0.2+
  approvals:               # optional; server.tool, server.* or * → allow | ask | deny
    musterbook.memory.write: ask        # memory writes and appends are always at least ask
    exeat.run: ask                   # ask before every sandbox run (default: allow)
  max_steps: 25            # model calls per run
  approval_timeout_secs: 300   # an unanswered ask is refused
exeat:                     # optional; no projects means no exeat.run tool
  projects: ["/Users/you/code/app"]  # absolute folders the model may hand to exeat
  max_minutes: 60          # skipperd stops a sandbox run after this
```
Skipper reads the config again on every message, so you don't need to restart after editing it. `skipper validate config ~/Skipper/config.yaml` checks it against the schema.

### Frontier models through exeat (M5)

```yaml
models:
  aliases:
    frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
    frontier/gpt:    { via: exeat, provider: openai,    model: "gpt-5" }
    frontier/grok:   { via: exeat, provider: xai,       model: "grok-4" }
```
`skipper chat --alias frontier/claude "…"` sends the call over the exeat socket to `POST /v1/egress/{provider}/…`. OpenAI and xAI use `v1/chat/completions`; Anthropic has no such route at exeat, so skipperd translates to the Messages API (`v1/messages`, `anthropic-version: 2023-06-01`), tools included. skipperd sends only fixed placeholders (`x-api-key: exeat-egress-anthropic-placeholder`, `Authorization: Bearer exeat-egress-openai-placeholder` or `…-xai-placeholder`) plus `x-exeat-client: skipperd`; exeat swaps in the real key. Skipper never sees one, and the placeholders never reach a trace.

An alias is usable only when exeat's `/v1/health` lists the `egress.v1` capability and the provider under `egress.providers` (checked on each message). Otherwise it is refused with the E1 error. If exeat refuses a call (403 `egress_denied`, for example `model_not_allowed`) or a daily cap is reached (429 `egress_cap_exceeded`, with the reset time), the run ends with that reason in the trace and is not retried. `skipper models` lists the aliases, which ones are usable now, and each provider's models.

### Musterbook (optional memory)

skipperd finds Musterbook only through `tools.mcp_servers` in `config.yaml`; it never looks for it on disk. Leave it out and everything works the same, with no tools offered to the model. `skipper tools` starts each `trust: host` server, lists its tools and stops it:
```
$ skipper tools
{ "servers": [ { "name": "musterbook", "status": "ok", "tools": ["musterbook.memory.search", …] } ],
  "memory_server": "musterbook",
  "approvals": { "musterbook.memory.write": "ask", "musterbook.memory.append": "ask" } }
```
In a run the model sees `musterbook__memory__search` and friends (OpenAI function names can't contain dots); the trace records `musterbook.memory.search`. Reads go straight through. A write or append pauses the run until you answer it:
```
$ skipper chat "remember that I surf Goldenwest at 6"
[tool] musterbook.memory.search …
[approval needed] musterbook.memory.write: Surf spots
  in another terminal: skipper approve tc_01…   or   skipper deny tc_01…
```
Nobody answering within `approval_timeout_secs` counts as no. Skipper never approves anything itself. Every memory call is traced as `memory.read` or `memory.write` (`op: append` for appends) with Musterbook's path, `mem_` id and hash, and writes carry the run id as their `source`. `skipper memory surf spots` searches memory directly.

A server that is missing or broken is reported as a system message and never stops a chat.

### exeat (optional sandboxed work)

List the folders the model may work on under `exeat.projects`. The model then gets one more tool, `exeat.run {agent, task, project, model?}`, with `agent` one of claude, codex, grok or ollama. skipperd:

1. checks the project against the list and the task the way exeat does (8 KiB at most, no NUL, can't start with `-`, no keys);
2. connects to `~/.exeat/exeat.sock` (or `$EXEAT_SOCKET`), subscribes to exeat's events and calls `POST /v1/runs` with `{project, agent, prompt}`;
3. forwards exeat's approval events to you as they are, and records them in the trace. You answer in the exeat app or with `skipper approve ap_…` / `skipper deny ap_…`, which goes to exeat's own route;
4. polls `GET /v1/sessions` until the sandbox exits, then gives the model the exit code and the end of the output, marked as untrusted text. `skipper cancel run_…` stops the sandbox.

Only one exeat run happens at a time, so approvals can be matched to the right run until every approval carries its `sandbox` id.

## The socket API

```sh
S="$HOME/Library/Application Support/Skipper/skipper.sock"
curl --unix-socket "$S" http://skipper/v1/health
curl --unix-socket "$S" -X POST http://skipper/v1/conversations                          # {"id":"conv_…"}
curl --unix-socket "$S" -N "http://skipper/v1/events?conv=conv_…" &                       # SSE
curl --unix-socket "$S" -X POST -H 'content-type: application/json' \
     -d '{"content":"hello"}' http://skipper/v1/conversations/conv_…/messages           # 202 {"run":"run_…","plan":…}
curl --unix-socket "$S" http://skipper/v1/runs/run_…
curl --unix-socket "$S" -X POST http://skipper/v1/runs/run_…/cancel
curl --unix-socket "$S" http://skipper/v1/conversations
curl --unix-socket "$S" http://skipper/v1/tools                                         # MCP servers and exeat.run
curl --unix-socket "$S" http://skipper/v1/models                                        # aliases and exeat egress model lists
curl --unix-socket "$S" http://skipper/v1/approvals                                     # waiting for you (Skipper and exeat)
curl --unix-socket "$S" -X POST http://skipper/v1/approvals/tc_…/approve                # or /deny; ap_… goes to exeat
curl --unix-socket "$S" "http://skipper/v1/memory/search?q=surf"                        # Musterbook's memory.search
```

Events on `GET /v1/events` (filter with `?conv=` or `?run=`). The stream opens with a `: connected` comment:
```
data: {"type":"run","run":{"id":"run_…","conv":"conv_…","state":"running","alias":"local/coder","plan":"plans/…md",…}}
data: {"type":"message","conv":"conv_…","run":"run_…","role":"assistant","delta":"Hel"}
data: {"type":"message","conv":"conv_…","run":"run_…","role":"assistant","content":"Hello."}
data: {"type":"tool","conv":"conv_…","run":"run_…","tc":"tc_…","tool":"musterbook.memory.write","state":"started"}
data: {"type":"approval","conv":"conv_…","run":"run_…","approval":{"id":"tc_…","kind":"tool","tool":"musterbook.memory.write","label":"…","state":"pending",…}}
data: {"type":"approval","conv":"conv_…","run":"run_…","approval":{…exeat's record, verbatim…}}
data: {"type":"tool","conv":"conv_…","run":"run_…","tc":"tc_…","tool":"musterbook.memory.write","state":"finished","ok":true,"summary":"…"}
data: {"type":"run","run":{"id":"run_…","state":"success",…}}
```

## Files

```
~/Skipper/                                            # $SKIPPER_HOME: yours to read, edit and back up
  config.yaml
  plans/2026-12-11-plan-a-saturday-surf-session.md   # flat front matter, task list with step markers
  sessions/conv_…/trace.jsonl                        # append-only; `skipper validate trace` checks it
  sessions/conv_…/summary.md                         # last run, rewritten at run end
~/Library/Application Support/Skipper/                # 0700; $SKIPPER_SOCKET overrides the socket path
  skipper.sock, skipperd.pid
~/Library/Caches/Skipper/index.sqlite                 # derived; delete any time; $SKIPPER_CACHE overrides the folder
```

`skipper paths` (or `skipperd --print-paths`) shows what's in effect. On Linux the socket falls back to `$XDG_RUNTIME_DIR/skipper/`, or `$SKIPPER_HOME/.run/` without it, and the cache to `$XDG_CACHE_HOME/skipper` or `~/.cache/skipper`.

## Layout

- `contract/`: JSON Schemas (`urn:skipper:schema:1:{common,trace-event,plan,session-summary,config}`) and fixtures. `common` and `plan` are copied verbatim into Musterbook. `cargo test` checks that the copies, the shared definitions and the key-tripwire cases still match when an Musterbook checkout is next to this repo (or at `$MUSTERBOOK_DIR`).
- `crates/skipper-contract`: validators, a front matter parser, the key tripwire and `paths` (every location, in one place).
- `crates/skipperd`: the daemon.
- `crates/skipper-cli`: the `skipper` binary and its socket client library.

License: Apache-2.0.
