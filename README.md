# Skipper

A small agent loop and its local daemon, `skipperd`, for the Shipyard stack on a Mac mini or Mac Studio. It runs on local models (Ollama, mlx_lm.server or LM Studio) and writes everything it does to plain files under `~/Shipyard`.

Status: milestone 2. Chat works end to end with no tools. Tools (through exeat), memory (through Almanac) and frontier models (through exeat egress) come next. See [SPEC.md](SPEC.md).

"Skipper" is a working name. Nothing here is published.

## What it does

- `skipperd` listens on `~/Shipyard/.run/skipper.sock` (directory 0700, socket 0600). It speaks HTTP/1.1 with JSON and Server-Sent Events, following exeat's API conventions: errors are `{"error":"..."}`.
- Every message starts a run:
  1. Skipper adds a step to the conversation's plan, `plans/<date>-<slug>.md`, by writing a temp file and renaming it.
  2. It re-reads the plan just before the model call, so anything you edit in Hashmark counts.
  3. It streams the reply from the model alias you picked.
  4. It appends each step to `sessions/<conv_id>/trace.jsonl`, then ticks the plan step.
- `index.sqlite` is derived from the traces. You can delete it at any time; it is rebuilt on start. If `skipperd` dies mid-run, the next start closes that run with `run.end` `error`.
- Skipper holds no keys. It never reads `~/.exeat`, sends no `Authorization` header, and its HTTP client has no TLS, so it can only reach `http://127.0.0.1`. Aliases that point anywhere else are refused until exeat ships egress (ask E1).
- Anything that looks like a key is replaced with `[redacted]` before it reaches the trace, the plan or the model.

## Build

```sh
cargo build --release      # Rust 1.85+; produces target/release/skipperd and target/release/skipper
cargo test --workspace     # contract fixtures plus end-to-end tests against a mock model server
```

## Run it on your Mac

```sh
export PATH="$PWD/target/release:$PATH"
skipper init               # writes ~/Shipyard/config.yaml with three local aliases
skipperd &                 # or run it in its own terminal tab
skipper chat "Plan a Saturday surf session at the pier"
skipper chat               # prompt loop; /exit to quit
```

`skipper chat` prints the conversation id and the plan path. Open the plan in Hashmark (`hashmark ~/Shipyard/plans/<file>.md`) and keep it open while you chat. Hashmark watches the file and its folder, so every temp-then-rename write shows up live. The `<!-- step:sN -->` markers never show.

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
```
Skipper reads the config again on every message, so you don't need to restart after editing it. `skipper validate config ~/Shipyard/config.yaml` checks it against the contract.

## The socket API

```sh
S=~/Shipyard/.run/skipper.sock
curl --unix-socket $S http://skipper/v1/health
curl --unix-socket $S -X POST http://skipper/v1/conversations                          # {"id":"conv_…"}
curl --unix-socket $S -N "http://skipper/v1/events?conv=conv_…" &                       # SSE
curl --unix-socket $S -X POST -H 'content-type: application/json' \
     -d '{"content":"hello"}' http://skipper/v1/conversations/conv_…/messages           # 202 {"run":"run_…","plan":…}
curl --unix-socket $S http://skipper/v1/runs/run_…
curl --unix-socket $S -X POST http://skipper/v1/runs/run_…/cancel
curl --unix-socket $S http://skipper/v1/conversations
```

Events on `GET /v1/events` (filter with `?conv=` or `?run=`). The stream opens with a `: connected` comment:
```
data: {"type":"run","run":{"id":"run_…","conv":"conv_…","state":"running","alias":"local/coder","plan":"plans/…md",…}}
data: {"type":"message","conv":"conv_…","run":"run_…","role":"assistant","delta":"Hel"}
data: {"type":"message","conv":"conv_…","run":"run_…","role":"assistant","content":"Hello."}
data: {"type":"run","run":{"id":"run_…","state":"success",…}}
```

## Files

```
~/Shipyard/
  config.yaml
  plans/2026-12-11-plan-a-saturday-surf-session.md   # flat front matter, task list with step markers
  sessions/conv_…/trace.jsonl                        # append-only; `skipper validate trace` checks it
  sessions/conv_…/summary.md                         # last run, rewritten at run end
  index.sqlite                                       # derived; delete any time
  .run/skipper.sock, .run/skipperd.pid
```

## Layout

- `contract/`: JSON Schemas and fixtures for contract v0.1.
- `crates/skipper-contract`: validators, a front matter parser and the key tripwire.
- `crates/skipperd`: the daemon.
- `crates/skipper-cli`: the `skipper` binary and its socket client library.

License: Apache-2.0.
