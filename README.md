# planloop

[![CI](https://github.com/shipyard-media/planloop/actions/workflows/ci.yml/badge.svg)](https://github.com/shipyard-media/planloop/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

planloop is a thin agent loop and local daemon (`planloopd`) that keeps any model, local open-weight or frontier, on the task you gave it. Every task gets an explicit plan file on disk that you can read and edit. By default the model works in a plain tool loop and may keep its own checklist in that file with `plan.update`. With `tools.plan_steps: true`, planloop instead works through the plan one step at a time and does not tick a step or call a run done unless a tool call shows the step actually happened. Local and frontier models are reached through one OpenAI-compatible alias.

## What it does and why

Models drift on multi-step work in different ways. Small models lose their place. Frontier models declare victory early, skip a step or wander off scope. planloop gives every task a plan file and re-reads it before each model call, so progress lives on disk instead of in the model's context. With `tools.plan_steps: true` the model never decides on its own that a step is done: planloopd checks each step against the tool calls in the run's trace.

planloop is the loop at the center of a personal agent setup. [Musterbook](https://github.com/shipyard-media/musterbook) supplies your memory and skills, [exeat](https://github.com/shipyard-media/exeat) sandboxes risky work and holds the approvals, and cronloop runs tasks on a schedule. Each piece works on its own.

- **Done means done** (with `tools.plan_steps: true`). A step that changes something is ticked only after a write to the target it names has landed. A reply, a read or a failed call does not count. Each ticked step records the call that proved it.

- **Plan files on disk are the source of truth.** Each conversation gets `plans/<date>-<slug>.md`, a Markdown task list written atomically (temp file, then rename). Edit it while a run is going; your edits count.
- **A local Rust daemon.** `planloopd` listens on a Unix socket (directory 0700, socket 0600) and speaks HTTP/1.1 with JSON and Server-Sent Events. There is no TCP listener.
- **Tools go through MCP.** `planloopd` starts the MCP servers named in `config.yaml` over stdio. Without them it works the same, just with no tools.
- **Risky execution and approvals go through exeat.** planloop never runs model-written commands itself (risky execution goes through exeat) and never approves anything. The one thing that can run on the Mac itself is a command a person allowed on a card, and Kip for Mac runs it after checking that OK itself ([SPEC.md §2](SPEC.md)). Code runs only through `exeat.run`, in exeat's sandbox, on project folders you list. Tool calls that need a yes pause until you answer (`planloop approve tc_…` / `planloop deny tc_…`).
- **No keys.** Local aliases can only reach `http://127.0.0.1`. Frontier models (Anthropic, OpenAI, xAI) go through exeat's egress, which holds the real keys; planloop sends only fixed placeholders. Anything that looks like a key is replaced with `[redacted]` before it reaches a trace, a plan or the model.
- **Plain files.** Traces are append-only `sessions/<conv_id>/trace.jsonl`. The SQLite index is derived and can be deleted at any time.

Status: v0.1. The design is in [SPEC.md](SPEC.md).

## Install

planloop runs on macOS and Linux. The first release is v0.1.0. Homebrew and crates.io installs work once v0.1.0 is tagged and published; until then, build from source.

**Homebrew** (builds from source; Homebrew brings its own Rust):

```sh
brew install shipyard-media/tap/planloop   # installs planloop and planloopd
```

**Cargo** (Rust 1.89 or newer):

```sh
cargo install --locked planloopd planloop   # installs planloopd and planloop into ~/.cargo/bin
```

**From source:**

```sh
git clone https://github.com/shipyard-media/planloop.git
cd planloop
cargo build --release --locked      # produces target/release/planloopd and target/release/planloop
cargo test --workspace --locked     # optional
cargo install --locked --path crates/planloopd       # optional: put both binaries on your PATH
cargo install --locked --path crates/planloop
```

Check it with `planloop --version` and `planloopd --version`.

The workspace has three crates:

- `planloop-contract`: validators, a front matter parser, the key tripwire and `paths`.
- `planloopd`: the daemon.
- `planloop`: the `planloop` binary and its socket client library.

## Quickstart

```sh
export PATH="$PWD/target/release:$PATH"   # only for a source build you didn't install
planloop init               # writes ~/Planloop/config.yaml with three local aliases
planloopd &                 # or run it in its own terminal tab
planloop chat "Plan a Saturday surf session at the pier"
planloop chat               # prompt loop; /exit to quit
```

`planloop init` points `local/coder` at Ollama (`http://127.0.0.1:11434/v1`), `local/fast` at mlx_lm.server (port 8080) and `local/chat` at LM Studio (port 1234). Set each `model:` to one you have, for example a name from `ollama list`:

```sh
ollama pull qwen2.5-coder:7b
```

`planloop chat` prints the conversation id and the plan path. This plan came from that command on a local model:

```markdown
---
schema: 1
id: plan_01M9MCA4QYVXRJPBBPCSQ2MYMY
status: done
conv: conv_01M9MCA4QW0XVYAR49J162B7SE
owner: planloop
run: run_01M9MCA4QXYJ9AB4PCMF1ETJNN
title: Plan a Saturday surf session at the pier
created: 2026-12-11T21:41:15.646-08:00
updated: 2026-12-11T21:42:25.218-08:00
---
# Plan a Saturday surf session at the pier

Planloop keeps this plan. Tick a box, add a step, or reword one; Planloop reads your edits before it answers.

- [x] Plan a Saturday surf session at the pier <!-- step:s1 -->
```

Open the plan in Hashmark (`hashmark ~/Planloop/plans/<file>.md`) and keep it open while you chat. Hashmark watches the file, so every write shows up live. The `<!-- step:sN -->` markers never show.

Continue a conversation with `planloop chat --conv conv_…`, pick a model with `--alias local/fast`, and cancel a run with `planloop cancel run_…`. `planloop --help` lists every command.

### How a run works

1. planloop adds a step to the conversation's plan.
2. It re-reads the plan just before the model call, so anything you edited counts.
3. It streams the reply from the model alias you picked, offering the run's tools.
4. When the model calls a tool, planloop checks the approval policy, calls it, and feeds the result back, for as many model calls as the work takes. When the model can hold no more, older work is summed up. A run ends early only at the daily limit, at the amount set for one request ($5) when nobody says to go on, when there is no room left, or when it keeps repeating itself, and then it still answers with what it found.
5. It appends each step to `sessions/<conv_id>/trace.jsonl`, then ticks the plan step.

Each planned step starts with a tag that says what evidence it needs: `(read)` a successful tool call, `(change)` a write that landed on the file, URL or table the step names, `(reply)` the final answer, `(think)` nothing. planloop checks the step against that, not against the model's say-so. The planner writes the tags, and you can write them in steps you add. A step with no tag is judged from its wording, as before. If a step's wording reads like a change but its tag asks for less, planloop follows the tag and adds a note to the trace so you can check that step.

If `planloopd` dies mid-run, the next start closes that run with `run.end` `error`.

## Configuration

`~/Planloop/config.yaml`:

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
  mcp_servers:             # optional; started by planloopd over stdio for each run
    musterbook:  { command: "musterbook", args: ["mcp"], trust: host }
    hashmark: { command: "hashmark", args: ["mcp"], trust: host }   # DMG/Homebrew Hashmark 1.0.2+
    shop: { trust: remote, remote: shop }  # a remote MCP server exeat keeps, with its token (optional:
                                           # servers added in exeat are found without an entry)
  approvals:               # optional; server.tool, server.* or * → allow | ask | deny
    musterbook.memory.write: ask        # memory writes and appends are always at least ask
    exeat.run: ask                   # ask before every sandbox run (default: allow)
  # max_steps: 300         # at most this many model calls per run (default: no limit; 25 and 100,
                           # the old defaults, also mean no limit)
  approval_timeout_secs: 1800  # an unanswered ask or question is refused
  card_wait_secs: 43200    # the same in an app conversation, where a card stays up: 12 hours
  toolsets:                # optional; add sets, or replace a built-in one
    mail: ["gmail.*"]
  default_toolsets: [files, memory, ask, notify]   # what a run gets when it names none; absent: every tool
exeat:                     # optional; no projects means no exeat.run tool
  projects: ["/Users/you/code/app"]  # absolute folders the model may hand to exeat
  max_minutes: 60          # planloopd stops a sandbox run after this
  default_agent: claude    # exeat.run's agent when the request names none (default: Claude Code)
  tools: { project: "/Users/you/code/app" }   # exeat.read, write, edit, glob, grep, exec, web_fetch
```

planloop reads the config again on every message, so you don't need to restart after editing it. `planloop validate config ~/Planloop/config.yaml` checks it against the schema. Config can only make tool policy stricter.

### Frontier models through exeat

```yaml
models:
  aliases:
    frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
    frontier/gpt:    { via: exeat, provider: openai,    model: "gpt-5" }
    frontier/grok:   { via: exeat, provider: xai,       model: "grok-4" }
    frontier/gemini: { via: exeat, provider: gemini,    model: "<a Gemini model id>" }
```

`planloop chat --alias frontier/claude "…"` sends the call over the exeat socket to `POST /v1/egress/{provider}/…`. OpenAI, xAI and Google Gemini use `v1/chat/completions` (Gemini needs an exeat with Gemini egress, which sends it to Google's OpenAI-compatible API); Anthropic has no such route at exeat, so planloopd translates to the Messages API (`v1/messages`, `anthropic-version: 2023-06-01`), tools included. planloopd sends only fixed placeholders plus `x-exeat-client: planloopd`; exeat swaps in the real key.

An alias is usable only when exeat's `/v1/health` lists the `egress.v1` capability and the provider under `egress.providers`. If exeat refuses a call (403 `egress_denied`) or a daily cap is reached (429 `egress_cap_exceeded`), the run ends with that reason in the trace and is not retried. `planloop models` lists the aliases, which ones are usable now, and each provider's models.

### Memory through Musterbook

`planloop tools` starts each `trust: host` server, lists its tools and stops it. With Musterbook configured:

```console
$ planloop tools
{
  "servers": [
    {
      "name": "musterbook",
      "trust": "host",
      "command": "musterbook",
      "status": "ok",
      "tools": [
        "musterbook.memory.search",
        "musterbook.memory.read",
        "musterbook.memory.write",
        "musterbook.memory.append",
        "musterbook.skills.list",
        "musterbook.skills.read",
        "musterbook.memory.import_preview"
      ]
    }
  ],
  "memory_server": "musterbook",
  "approvals": {
    "musterbook.memory.write": "ask",
    "musterbook.memory.append": "ask"
  }
}
```

In a run the model sees `musterbook__memory__search` and friends (OpenAI function names can't contain dots); the trace records `musterbook.memory.search`. Reads go straight through. A write or append pauses the run and prints `[approval needed]` with the tool and a `tc_…` id; answer it from another terminal with `planloop approve tc_…` or `planloop deny tc_…`. Nobody answering within `approval_timeout_secs` counts as no. Every memory call is traced as `memory.read` or `memory.write` (`op: append` for appends). `planloop memory surf spots` searches memory directly.

A server that is missing or broken is reported as a system message and never stops a chat.

### Tools and tool sets

A run gets the tools of every `trust: host` MCP server, `exeat.run` when `exeat.projects` is set, and the usual agent tools when `exeat.tools` is set: `exeat.read`, `exeat.write`, `exeat.edit`, `exeat.glob`, `exeat.grep`, `exeat.exec` and `exeat.web_fetch` (and `exeat.web_screenshot` with an exeat that has it). With a project folder set, `user.send_file` lets the agent send the person a file from it (a screenshot, a picture or video it made, a document); it shows in the conversation. planloopd starts `exeat mcp --project …` for those, so every call runs as one command in an exeat sandbox, under exeat's policy, approvals and audit log. Nothing runs on your Mac directly.

A run that has any tools also gets two of planloop's own:

- `user.ask {question}` stops and waits for your answer. `planloop chat` asks you at the terminal. From elsewhere, `planloop answer tc_… your answer`, or `planloop deny tc_…` to decline. After `approval_timeout_secs` with no answer, the model is told you did not answer.
- `user.notify {message}` sends you a message without waiting. `planloop chat` prints it as `[message] …`, and it is a `notify` event on `GET /v1/events`.

Both count as reads, so they never prove a `(change)` step. Turn either off with `approvals: { user.ask: deny }`.

When GitHub is connected in exeat (`GET /v1/connections/github` says `connected` and `GET /v1/health` advertises `"github_egress"`, matching `"github_egress": true` in `GET /v1/setup`), every chat turn also gets four read-only GitHub tools and a short note naming the account, its owners and repositories, so the model never asks for repository links or a `gh` sign-in:

- `github.overview`: the account, the owners (organizations) it works in, and the connected repositories.
- `github.list_repos {owner?}`: connected repositories, and with an owner its public repositories.
- `github.list_projects {owner, include_closed?}`: an organization's or user's GitHub Projects (often the roadmap).
- `github.read_project {owner, number, max_items?}`: a project's fields and options, its items with their field values (Status and the like), and item counts by Status.

planloopd never holds a GitHub token and makes zero direct `https://api.github.com` calls: all REST reads (`GET /v1/egress/github/<rest-path>`) and read-only GraphQL queries (`POST /v1/egress/github/graphql`) route over exeat's Unix socket with `Authorization: Bearer exeat-egress-github-placeholder` and `x-exeat-client: planloopd`. Tool outputs are redacted with `redact_secrets` before reaching the model or trace. If `github_egress` is absent from exeat's `/v1/health`, `github.*` tools are not advertised and turns continue normally. The `github` tool set names them; `approvals: { "github.*": deny }` turns them off.

When Google is connected in exeat (`GET /v1/connections/google` says `connected` and `GET /v1/health` advertises `"google_egress"`), chat turns get tools for whichever of Gmail and Google Calendar the person shared, and a note that names the account:

- `google.mail_search {query?, max?}` and `google.mail_read {id}`: Gmail search syntax, then one email's text.
- `google.mail_draft {to, cc?, subject, body, reply_to?}`: a draft in the person's mailbox. Nothing is sent.
- `google.mail_send {...}` and `google.mail_trash {id}`: always an Allow card first.
- `google.calendar_events {calendar?, from?, to?, query?, max?}`: the next 7 days by default.
- `google.calendar_create`, `google.calendar_update`, `google.calendar_delete`: always an Allow card first; Google emails the attendees.

Sending, trashing and calendar changes are built-in approvals like memory writes: `approvals` can make them `deny` but never `allow`. Calls go over exeat's socket to `/v1/egress/google/gmail/...` and `/v1/egress/google/calendar/...` with `Authorization: Bearer exeat-egress-google-placeholder`; planloopd never holds a Google token. Email and event text reaches the model marked as other people's words. The `google` tool set names these tools.

Tool sets pick which tools a run is offered, the way Hermes toolsets and OpenClaw tool groups do. The built-in sets are `files` (read, write, edit, glob, grep), `web` (web.search, web_fetch, web_screenshot), `exec`, `delegate` (`exeat.run`), `memory` (`musterbook.*`), `ask` and `notify` (user.notify, user.send_file), `schedule`, `github` and `google`. `tools.toolsets` adds sets or replaces one. A message names its sets with `planloop chat --toolsets files,web …` (or `"toolsets"` in the API body). Without that, a run gets `default_toolsets`, and with neither it gets every tool. Fewer tools help small models pick the right one. A denied tool stays off whatever set names it.

### Sandboxed work through exeat

List the folders the model may work on under `exeat.projects`. The model then gets one more tool, `exeat.run {agent?, task, project, model?}`, with `agent` one of claude, codex, grok, agy (Google's Antigravity CLI, for Gemini models) or ollama. The model names an agent only when you asked for one. Otherwise Claude Code runs the task (`exeat.default_agent`, or the default picked in an app, changes that). If exeat's `GET /v1/setup` shows Claude Code isn't in the loaded policy or has no sign-in or key, the first agent that is ready runs instead (Claude Code, then Codex, then any other the policy defines; never a local model unasked), and the result tells the model which one ran and why, so it can tell you. With no agent ready, no run starts and the error says what to sign in to. planloopd checks the project against the list, calls exeat over `~/.exeat/exeat.sock` (or `$EXEAT_SOCKET`), and forwards exeat's approval events to you as they are. You answer in the exeat app or with `planloop approve ap_…` / `planloop deny ap_…`. When the sandbox exits, the model gets the exit code and the end of the output, marked as untrusted text. Only one exeat run happens at a time.

### Subscription coding agents and provider ToS

`planloop` never extracts, stores, or proxies consumer OAuth tokens (Claude.ai or Google Antigravity). Direct HTTP stages (planning, routing, vision, review, and re-review) use API keys through `exeat` egress or local models. Subscription coding agents (`agent/claude`, `agent/codex`, `agent/agy`, `agent/grok`) run each vendor's unmodified CLI authenticated through its own login flow — never as a raw HTTP model proxy. For Google Antigravity (`agent/agy`), `planloopd` uses `exeat` when `exeat` configures `agy`, and otherwise discovers and invokes the unmodified host `agy` CLI in headless mode (`agy -p`) for conversational turns (forwarding image attachments via `--add-dir`, defaulting bare `agent/agy` to `gemini-4-neon-medium`), read-only planning and review stages (defaulting bare `agent/agy` to `gemini-4-neon-high`), and coding/revise stages (passing `--mode accept-edits` and defaulting bare `agent/agy` to `gemini-4-hydrogen-high`; set `PLANLOOP_AGY_BIN` to override or `none` to disable).

## The socket API

```sh
S="$HOME/Library/Application Support/Planloop/planloop.sock"
curl --unix-socket "$S" http://planloop/v1/health
curl --unix-socket "$S" -X POST http://planloop/v1/conversations                          # {"id":"conv_…"}
curl --unix-socket "$S" -N "http://planloop/v1/events?conv=conv_…" &                       # SSE
curl --unix-socket "$S" -X POST -H 'content-type: application/json' \
     -d '{"content":"hello"}' http://planloop/v1/conversations/conv_…/messages           # 202 {"run":"run_…","plan":…}
curl --unix-socket "$S" http://planloop/v1/runs/run_…
curl --unix-socket "$S" -X POST http://planloop/v1/runs/run_…/cancel
curl --unix-socket "$S" http://planloop/v1/runs/run_…/steps                              # what it did, with its notes and thoughts
curl --unix-socket "$S" http://planloop/v1/conversations
curl --unix-socket "$S" http://planloop/v1/conversations/conv_…/messages                  # what you and the agent said
curl --unix-socket "$S" -X PUT -H 'content-type: application/json' \
     -d '{"run":"run_…","item":0,"done":true}' http://planloop/v1/conversations/conv_…/ticks  # tick the first item of a list in a reply
curl --unix-socket "$S" "http://planloop/v1/made?limit=60"                               # what the agent made, in every conversation
curl --unix-socket "$S" -X PATCH -H 'content-type: application/json' \
     -d '{"title":"Dog demo"}' http://planloop/v1/conversations/conv_…                   # rename; null clears
curl --unix-socket "$S" -X PUT -H 'content-type: application/json' \
     -d '{"ids":["conv_…","conv_…"]}' http://planloop/v1/conversations/order             # your own order, top first
curl --unix-socket "$S" -X DELETE http://planloop/v1/conversations/conv_…                 # stops its run, removes its files
curl --unix-socket "$S" http://planloop/v1/tools                                         # MCP servers and exeat.run
curl --unix-socket "$S" http://planloop/v1/models                                        # aliases and exeat egress model lists
curl --unix-socket "$S" http://planloop/v1/approvals                                     # waiting for you (planloop and exeat)
curl --unix-socket "$S" -X POST http://planloop/v1/approvals/tc_…/approve                # or /deny; ap_… goes to exeat
curl --unix-socket "$S" -X POST -d '{"always":true}' http://planloop/v1/approvals/ap_…/approve  # Always Allow a site
curl --unix-socket "$S" http://planloop/v1/sites                                         # sites the person always allows
curl --unix-socket "$S" -X DELETE http://planloop/v1/sites/example.com                   # stop allowing one
curl --unix-socket "$S" http://planloop/v1/skills                                        # the skills Kip has, on or off
curl --unix-socket "$S" -X POST -H 'content-type: application/json' \
     -d '{"text":"Goldenwest"}' http://planloop/v1/approvals/tc_…/answer                # answer a user.ask question
curl --unix-socket "$S" "http://planloop/v1/memory/search?q=surf"                        # Musterbook's memory.search
curl --unix-socket "$S" "http://planloop/v1/schedule?finished=1"                         # reminders and scheduled tasks
curl --unix-socket "$S" -X POST http://planloop/v1/schedule/sch_…/done                   # a reminder that went off (its `rang`) is done
curl --unix-socket "$S" -X POST -H 'content-type: application/json' \
     -d '{"minutes":10}' http://planloop/v1/schedule/sch_…/later                         # or goes off again in ten minutes
```

Errors are `{"error":"…"}`. `GET /v1/events` streams run, message, tool, approval (questions are approvals with `kind: question`), notify, conversation (renamed, titled, symbol, deleted) and conversations (reordered) events, and takes `?conv=` or `?run=`. A message body may carry `"toolsets": ["files", "web"]`.

### Steps

What the agent did for a request is one ordered list, read from the trace: the stages of a coding job, tool calls (a subscription agent's own ones too, when its output tells them), notes (text it wrote for the job, such as its plan) and thoughts, when a model shares them. A row is

```json
{"id":"tc_…","run":"run_…","n":3,"kind":"tool","tool":"files.edit","target":"index.html","state":"finished","ok":true,"ms":840,"parent":"stage-12","ts":"…"}
```

with `kind` one of `stage` (then `stage` is plan, code, verify, review, revise or re_review), `tool`, `note` or `thought`, `state` started or finished, and `parent` the stage it happened in. Notes and thoughts say `"has_text": true` in place of their text, which only `GET /v1/runs/{id}/steps` has.

- While a run goes, `GET /v1/events` sends a `step` event with the whole row each time one starts or changes, and `run.time` (`{run, state, ms, waited_ms}`, where `waited_ms` is the time it waited for a person) once it ends.
- `GET /v1/conversations/{id}/messages` has the same rows as `steps`, and the same times as `runs`. `work` stays for older apps.
- Text from a stage of a coding job never streams as the reply, and notes and thoughts are never sent back to a model. The trace keeps up to 16 KB for each and 256 KB for a run (`step.text`).

### Ticks, and what was made

A reply can hold a list to tick off: Markdown task items (`- [ ] Headlamp`), counted from 0 over all of a run's replies, leaving out code blocks. `PUT /v1/conversations/{id}/ticks` ticks one or takes the tick off, sends every app a `tick` event (`{conv, run, item, done}`), and later turns give the model the reply with those ticks. `GET /v1/conversations/{id}/messages` has them as `ticks`, `[{run, item, done}]`, and the reply's own text stays as it was written.

`GET /v1/made` lists the pages and files the agent showed or sent in every conversation, newest first, as `{conv, title, run, ts}` with a `preview` or an `attachment`. A page shown again is there once. `next` in the answer goes in `?before=` for the ones after.

`PUT /v1/looked` notes that the person just looked at an app, and `GET` gives when that last was, on any device (`{"at": "…"}`), so what they read on one isn't news on another.

`PUT /v1/conversations/{id}/seen` says a conversation is on someone's screen. Their apps get a `seen` event (`{conv}`), so the one that sends notifications to closed devices leaves that conversation out, or takes back a notification it already sent. planloopd keeps nothing about it.

A conversation in `GET /v1/conversations` has `last_state`, how its last run went: `success`, `error`, `cancelled` or `running`.

## Reaching planloopd from your phone

The native apps (Kip on Mac, iPhone and iPad) talk to the same API over the network. planloopd
serves it on one address you name, next to the socket, and only for requests that carry a
paired device's token. The usual way is to keep that address on this Mac and let Tailscale put HTTPS in front of
it, so the apps reach `https://<machine>.<tailnet>.ts.net` with a real certificate:

1. In the Tailscale admin console, on the DNS page, turn on MagicDNS and HTTPS Certificates
   (both work on the free Personal plan).
2. Serve planloopd on this Mac only, and put Tailscale in front of it:

   ```sh
   tailscale serve --bg 7878                    # https://<machine>.<tailnet>.ts.net -> http://127.0.0.1:7878, kept across restarts
   PLANLOOP_LISTEN=127.0.0.1:7878 planloopd
   ```

3. Print the pairing link and open it on the device that runs Kip:

   ```sh
   PLANLOOP_LISTEN=127.0.0.1:7878 PLANLOOP_PUBLIC_URL=https://studio.tail1234.ts.net planloopd --pair
   ```

`tailscale serve status` shows the https address, and `tailscale serve reset` stops serving.

- Off unless `PLANLOOP_LISTEN` is set. It takes an IP address, not a name.
- Every request needs `Authorization: Bearer <token>` with a paired device's token, including
  requests that `tailscale serve` forwards from `127.0.0.1`; without it the answer is `401` with
  `"code": "unpaired"`. A device's token can do what the socket allows, approvals included.
- Each device has its own token. A device gets it by trading a one-time pairing code:
  `POST /v1/pair {"code": "…", "name": "Todd's iPhone"}` answers `{device, token}` and needs no
  token itself. A code works once and for 10 minutes. Only SHA-256 hashes of tokens and codes are
  kept, in `devices.json` (0600) next to the socket.
- `--pair` makes a code and prints a `kip://pair?url=…&code=…` link. Open it on the device that
  runs Kip, or paste it into Kip's settings.
- `planloopd devices list`, `planloopd devices remove <id>` and
  `planloopd devices add --name <name> [--admin]` (prints the new token once, as JSON) manage
  devices from this Mac; a running planloopd sees the change at once. An admin device (the Mac
  app) can do the same over the network: `GET /v1/devices`, `POST /v1/devices/pairing`
  (`{code, expires, url, link}`) and `DELETE /v1/devices/{id}`. Other devices get `403` with
  `"code": "not_admin"`. The socket has these routes too. Over the network, each listed device
  says whether it's the one asking (`current`). A removed device is out at once: its next request
  gets `401`, and an event stream it has open ends within a few seconds.
- A token made before devices, in `remote-token`, still works and shows as the admin device
  `dev_legacy` until you remove it, which deletes the file.
- `PLANLOOP_PUBLIC_URL` is the https address a proxy in front answers on, with no path. `--pair`
  links to it instead of the bound address. It needs `PLANLOOP_LISTEN`.
- Event streams (`/v1/events`) work through `tailscale serve`; planloopd sends a keepalive every
  15 seconds.
- With HTTPS Certificates on, the machine's name and your tailnet's name are published in the
  public Certificate Transparency logs. Pick a machine name you don't mind being public.

Without `tailscale serve`, planloopd can listen on the Tailscale or home network address itself.
That listener is plain HTTP, so it refuses addresses the internet can reach and refuses
`0.0.0.0`/`::`. Allowed: loopback, private (`10/8`, `172.16/12`, `192.168/16`), Tailscale's
`100.64/10` and IPv6 unique local (`fc00::/7`). Apple's App Transport Security blocks plain HTTP
to an IP address by default on iOS 17 and macOS 14, so an app has to list those addresses as
exceptions to use it; the https address above needs none.

```sh
PLANLOOP_LISTEN=100.101.102.103:7878 planloopd --pair    # this Mac's Tailscale address and a port
curl -H "Authorization: Bearer $TOKEN" https://studio.tail1234.ts.net/v1/health
```

## Files

```
~/Planloop/                                            # $PLANLOOP_HOME: yours to read, edit and back up
  config.yaml
  plans/2026-12-11-plan-a-saturday-surf-session.md   # flat front matter, task list with step markers
  sessions/conv_…/trace.jsonl                        # append-only; `planloop validate trace` checks it
  sessions/conv_…/summary.md                         # last run, rewritten at run end
~/Library/Application Support/Planloop/                # 0700; $PLANLOOP_SOCKET overrides the socket path
  planloop.sock, planloopd.pid, devices.json           # devices.json once a device is paired
~/Library/Caches/Planloop/index.sqlite                 # derived; delete any time; $PLANLOOP_CACHE overrides the folder
```

`planloop paths` (or `planloopd --print-paths`) shows what's in effect. On Linux the socket falls back to `$XDG_RUNTIME_DIR/planloop/`, or `$PLANLOOP_HOME/.run/` without it, and the cache to `$XDG_CACHE_HOME/planloop` or `~/.cache/planloop`.

`contract/` holds the JSON Schemas (`urn:planloop:schema:1:*`) and fixtures.

## How it fits the stack

planloop works on its own. These projects are optional neighbours:

Where planloop is heading, as the core of a personal agent, is proposed in [docs/PERSONAL-AGENT.md](docs/PERSONAL-AGENT.md).

- [exeat](https://github.com/shipyard-media/exeat): sandboxed execution, approvals and frontier egress. planloop hands it code to run and reaches frontier models through it.
- [Musterbook](https://github.com/shipyard-media/musterbook): the memory and skills store, reached as an MCP server.
- [Hashmark](https://github.com/shipyard-media/hashmark): the readable Markdown surface for plans, traces and memory.

## Contributing, security, license

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) (private vulnerability reports go through GitHub security advisories). Changes are listed in [CHANGELOG.md](CHANGELOG.md).

License: [Apache-2.0](LICENSE).

### Web search

Plain chat and subscription agents can use `web.search` in the `web` toolset.
Set `tools.web_search.provider` to `tavily` (default), `exa`, or `brave`.
Standard tool approvals apply. Search needs an exeat version and client policy
that support the selected route. Configure the provider credential in exeat.

| Provider | Egress route | Placeholder header | Proposed exeat secret |
|---|---|---|---|
| Tavily | POST /v1/egress/tavily/search | Authorization: Bearer exeat-egress-tavily-placeholder | TAVILY_API_KEY |
| Exa | POST /v1/egress/exa/search | x-api-key: exeat-egress-exa-placeholder | EXA_API_KEY |
| Brave | GET /v1/egress/brave/res/v1/web/search | X-Subscription-Token: exeat-egress-brave-placeholder | BRAVE_SEARCH_API_KEY |

Exeat must allow these routes for client `planloopd`, replace the placeholder
and forward to api.tavily.com, api.exa.ai or api.search.brave.com respectively.
