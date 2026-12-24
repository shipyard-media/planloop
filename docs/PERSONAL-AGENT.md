# planloop as the core of a personal agent

Status: proposal, December 14, 2026. Nothing here is built unless it says so. Once the direction is agreed, SPEC.md §2 and §5 change to match it.

## Why this document exists

planloop began as a plan-driven loop meant to make small models do better on multi-step work. On December 13 its goal became keeping any model on task inside a personal agent. Two things followed:

- **The benchmarks didn't back the old idea.** On the hard tasks, December 12 builds of the enforced plan loop scored *below* a plain tool loop for every model tried (Qwen 9B 16% vs 52%, Qwen 35B 40% vs 70%, Qwen 397B 45% vs 90%, Grok 4.7 74% vs 94%). PRs #22 and #23 fixed some of what those runs found, and the hard tasks have not been re-run since. Still, the evidence says a rigid outside plan gets in the way of a model handling surprises.
- **Todd is building his own personal agent,** partly to understand in depth how these systems work. planloop is the core of that agent: the loop that thinks, decides and acts.

The rule for this design is the same one used for tools: **copy what working harnesses do, don't invent.** Each section below says how Claude Code, Codex, OpenClaw and Hermes handle one mechanism, what planloop does today, and what planloop should do. Read it as a guide to how agents work as much as a plan.

## The pieces

| Piece | Job in the personal agent |
|---|---|
| **planloop** | The core: the agent loop, sessions, context, model choice, talking to the person |
| **exeat** | The hands and the keys: sandboxed tools (`exeat mcp`), model calls with keys kept out of the agent, approvals, audit |
| **Musterbook** | What the agent remembers and knows how to do: memory and skills, over MCP |
| **cronloop** | The clock: wakes the agent on a schedule, a ping or a file change. December 18: the schedule part is built into planloopd (`schedule.rs`: reminders and scheduled tasks); pings and file changes are not |
| UI and channels (later) | The face: menu-bar app, messages |

planloop never holds a key, never approves anything and never runs risky code on the host. That doesn't change. What a person may allow since December 24 is one command at a time on their own Mac (`mac.run`): Kip for Mac runs it in their own login, after checking their OK itself, and planloop only passes it along (SPEC.md §2).

## 1. The agent loop

**How others do it**

- **Codex:** the model "either (1) produces a final response to the user's original input, or (2) requests a tool call". The tool output is appended and the model is asked again, until it "stops emitting tool calls and instead produces a message for the user." ([Unrolling the Codex agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/))
- **Claude Code:** the same loop. Planning is a tool the model may use (`TodoWrite`), plus a plan mode the person turns on. ([sub-agents](https://code.claude.com/docs/en/sub-agents))
- **Codex** offers a `update_plan` tool with `plan` and `explanation` parameters, again a tool the model calls when it wants to. ([Codex post](https://openai.com/index/unrolling-the-codex-agent-loop/)) Third-party reports say a September 2026 release turned it off by default; unverified.
- **OpenClaw:** one Gateway process "owns session state end-to-end". Turns are serialized per session, and the loop runs intake, context assembly, inference, tool execution, streaming and persistence. ([agent loop](https://docs.openclaw.ai/concepts/agent-loop))
- **Hermes:** every entry point (CLI, gateway, API) calls one shared agent class. Its loop builds the prompt, resolves the provider, calls the model and loops over tool calls, then saves to the session store. ([architecture](https://hermesagent.com/docs/developer-guide/architecture))

None of them forces a plan on every run.

**planloop today:** every run starts with a planning call with no tools. Its steps go into a plan file, and a run can't end `done` until each step has evidence from a tool call (SPEC §5.2). `plan_steps: false` turns this off and gives a plain loop.

**planloop should:**

- **Plain loop by default:** `plan_steps` defaults to false.
- **Plan as a tool:** a `plan.update` tool in the TodoWrite / `update_plan` style. The model may write and tick its own checklist, which is saved to the plan file so the person can see and edit it. The plan file and human edits stay; the enforcement goes.
- **Done check (see §8):** when the model says it's finished, planloop checks its claims against what the tools actually did.

## 2. Context management

This is the most important mechanism for a long-running agent, and the one planloop lacks entirely.

**How others do it**

- **Claude Code** auto-compacts on a per-model window. On current 1M-window models it compacts at about 367K tokens by default. The summary "keeps your requests and key code snippets, but detailed instructions from early in the conversation may be lost". `/compact <focus>` steers it, and the project CLAUDE.md is re-read from disk afterwards. If the context refills right after each summary, it stops trying. ([how Claude Code works](https://code.claude.com/docs/en/how-claude-code-works), [model config](https://code.claude.com/docs/en/model-config), [memory](https://code.claude.com/docs/en/memory))
- **Codex** compacts "once the number of tokens exceeds some threshold". It now uses the Responses API's `/responses/compact`, which returns an encrypted compaction item. ([Codex post](https://openai.com/index/unrolling-the-codex-agent-loop/))
- **OpenClaw** compacts before a model request at 85% of the window, or the window minus the output reserve if that is smaller. It also compacts on `/compact`, and once after a provider says the request is too large:
  - It writes a checkpoint of at most 6,000 tokens, with sections Goal, Pending asks, In progress, Next, Done, Decisions, Constraints, Exact identifiers and Unverified.
  - It keeps the person's own messages verbatim, and the last 20,000 tokens unsummarized.
  - Before compacting it runs a silent "memory flush" turn that saves durable notes to disk.
  - It trims old tool results per request.

  ([compaction](https://docs.openclaw.ai/concepts/compaction), [session management](https://docs.openclaw.ai/reference/session-management-compaction))
- **Hermes** compresses when the prompt reaches 50% of the main model's window:
  - First, it replaces old tool outputs over 200 characters with a placeholder.
  - A cheaper auxiliary model then summarizes the middle turns into a structured summary: Goal, Constraints, Progress, Key Decisions, Relevant Files, Next Steps, Critical Context.
  - It keeps the first exchange and a recent tail.
  - If the auxiliary model fails, the main model writes the summary.

  ([context compression](https://hermesagent.com/docs/developer-guide/context-compression-and-caching))

The common pattern:

1. Measure tokens before each call.
2. Clear old tool outputs first, since that is cheap.
3. Summarize the middle into a structured checkpoint.
4. Keep the start, the person's words and a recent tail verbatim.
5. Save durable facts to memory before anything is thrown away.

**planloop today:** the whole conversation is re-sent on every model call. Tool results are capped at 16 KiB each, and that is the only limit. In the December 12 benchmarks this averaged about 25,000 input tokens per call, and input tokens were most of the $98.

**planloop should:**

- Estimate tokens before every call.
- Clear old tool outputs past a size, keeping a short note of what was there.
- Compact at a configurable fraction of the window into a structured checkpoint, with OpenClaw's or Hermes's sections as the starting point.
- Keep the person's messages and a recent tail verbatim.
- Run a memory flush to Musterbook first.
- Write each compaction to the trace, so the person can see what was summarized.

## 3. Prompt caching

**How others do it**

- **Claude Code** caches automatically. The prefix must match exactly: "a change anywhere in the prefix recomputes everything after it." Switching models recomputes everything, and so does switching plan mode in `opusplan`. ([prompt caching](https://code.claude.com/docs/en/prompt-caching))
- **Codex** keeps "the old prompt" as "an exact prefix of the new prompt". A mid-session change becomes a newly appended message, never an edit to an earlier one. Changing the tools, the model, or the sandbox or approval settings breaks the cache. ([Codex post](https://openai.com/index/unrolling-the-codex-agent-loop/))
- **Hermes**: "System prompt doesn't change mid-conversation." For Anthropic models, including through OpenRouter, it sets four cache breakpoints, one on the system prompt and three on the latest messages. ([compression and caching](https://hermesagent.com/docs/developer-guide/context-compression-and-caching))

**planloop today:**

- The plan file is re-read before every call and its contents go into the prompt, so the prefix changes whenever a step is ticked.
- No cache hints are sent.

**planloop should:**

- Keep the system prompt and tool list fixed for a session.
- Append changes, including plan edits and memory updates, as new messages instead of rewriting earlier ones.
- Send Anthropic-style cache breakpoints when the model supports them (through OpenRouter or exeat).
- Record cache reads in the trace, so the saving is visible.

## 4. Model routing

**How others do it**

- **Claude Code:**
  - `opusplan` "uses `opus` during plan mode, then switches to `sonnet` for execution."
  - Background work uses the `haiku` model.
  - A subagent's model comes from, in order: the call, the subagent's own setting, an environment variable, then the main model.

  ([model config](https://code.claude.com/docs/en/model-config), [sub-agents](https://code.claude.com/docs/en/sub-agents))
- **OpenClaw:**
  - Fallback has two stages: first rotate keys within the same provider, then move to the next model in a fallback list. It falls back on auth failures, rate limits, overload, timeouts, billing errors and unknown models, but never on a final refusal.
  - When the person picks a model explicitly, OpenClaw reports a failure instead of falling back.
  - Sub-agents and cron jobs can each have their own model.

  ([model failover](https://docs.openclaw.ai/concepts/model-failover))
- **Hermes:**
  - Side jobs (compression, vision, titles) are "auxiliary" tasks, each with its own model setting, sent to the main model unless overridden.
  - Delegated children can use their own model, for example a cheap one on OpenRouter.
  - Fallback providers are tried in order when the main provider fails.

  ([providers](https://hermesagent.com/docs/integrations/providers), [delegation](https://hermesagent.com/docs/user-guide/features/delegation))

**planloop today:** one alias per run, with a fallback list used only when a server can't be reached (`models.default`, `models.fallback`). Frontier aliases go through exeat egress, and planloop holds no keys.

**planloop should:**

- Add model roles, each naming an alias and falling back to `main` when unset:
  - `main`: the conversation;
  - `aux`: compaction, titles, memory flush;
  - `subagent`: delegated tasks;
  - optionally `planner`: the first turn of a long task, like `opusplan`.
- Fall back on the same errors OpenClaw does.
- Never fall back from a model the person picked explicitly.
- Default setup: everything through OpenRouter via exeat, with a cheap `aux` model.

## 5. Sessions

**How others do it**

- **OpenClaw** routes "every inbound message to a session based on where it came from":
  - direct messages share one session, and each group gets its own;
  - each cron run gets a fresh session;
  - sessions never reset unless the person opts into a daily or idle reset;
  - sessions are stored per agent in SQLite, with archived transcripts on disk.

  ([session](https://docs.openclaw.ai/concepts/session))
- **Hermes** keeps sessions in SQLite with full-text search. The agent can search past sessions with a tool. ([architecture](https://hermesagent.com/docs/developer-guide/architecture), [memory](https://hermesagent.com/docs/user-guide/features/memory))
- **Claude Code** writes "each message, tool use, and result" to a JSONL file. `--continue` and `--resume` reopen a session, and `--fork-session` copies it. ([how Claude Code works](https://code.claude.com/docs/en/how-claude-code-works))

**planloop today:**

- Conversations (`conv_`) and runs (`run_`), with a trace per conversation that is the record of truth, plus a derived SQLite index.
- A conversation is a coding-style thread.
- There is no notion of where a message came from, and no reset policy.

**planloop should:**

- Keep the trace as the record.
- Add a session key derived from the source of a message (chat, a cronloop job, a channel), so a cron job gets its own fresh session and the person's chat stays one long session.
- Add an opt-in idle or daily reset.
- Add a `session.search` tool over past sessions.

## 6. Delegation

**How others do it**

- **Claude Code:** "Each subagent runs in its own context window with a custom system prompt, specific tool access, and your permission rules"; only its final report returns. ([sub-agents](https://code.claude.com/docs/en/sub-agents))
- **Hermes:**
  - `delegate_task` starts a child with "a completely fresh conversation", and "only its final summary enters the parent's context".
  - Children can't use memory, messaging or cron.
  - Nesting depth defaults to 1.

  ([delegation](https://hermesagent.com/docs/user-guide/features/delegation))
- **OpenClaw:** sub-agents "run in their own session, return a summary", and can be given a cheaper model. ([FAQ](https://docs.openclaw.ai/help/faq/skills-and-automation))

**planloop today:** `exeat.run` hands a whole task to another agent (Claude Code, Codex, Grok) in an exeat sandbox. There is no in-process subagent.

**planloop should:**

- Add a `delegate` tool that starts a child run:
  - fresh context;
  - a tool set narrowed from the parent's;
  - the `subagent` model;
  - depth 1;
  - no `user.ask`, memory writes or scheduling;
  - only its final summary returns.
- Keep `exeat.run` for handing work to another agent entirely.

## 7. Memory and skills

**How others do it**

- **Claude Code** loads CLAUDE.md files and the first 200 lines of its auto memory at session start. ([memory](https://code.claude.com/docs/en/memory))
- **OpenClaw:**
  - `USER.md` and `MEMORY.md` load at session start, and daily notes are searchable.
  - "The model only remembers what gets saved to disk."

  ([memory](https://docs.openclaw.ai/concepts/memory))
- **Hermes:**
  - `MEMORY.md` (about 800 tokens) and `USER.md` (about 500) go into the system prompt as "a frozen snapshot at session start", so the cache prefix holds. Writes take effect next session.
  - Skills are disclosed progressively: a list of names, then a skill's text, then its files.

  ([memory](https://hermesagent.com/docs/user-guide/features/memory), [skills](https://hermesagent.com/docs/user-guide/features/skills))

**planloop today:** Musterbook is reachable as an MCP server (the `memory` tool set). Nothing is loaded automatically.

**planloop should:**

- Load a small memory snapshot from Musterbook at session start, frozen for the session (Hermes's approach, which keeps the cache).
- Offer skills by name and description, and load a skill's full text only when the model asks for it.
- Flush memory before compaction (§2).

## 8. Checking work: planloop's own contribution

This is the one place planloop does something the others don't. It is measured before it becomes a default.

**How others do it:** the harnesses above trust the model's final message. The usual advice is to give the model a way to verify its own work, such as tests, which still relies on the model choosing to verify.

**planloop today:** every plan step needs evidence from a tool call that landed before the run may end `done`. The rules are long and precise (SPEC §5.2). Enforced on every step, this is the loop that scored below a plain loop.

**planloop should:**

- Keep the evidence rules and move them to one point: the end of a run. Then the check costs nothing while the model works and doesn't fight its own planning.
- **Done check:** when the model says it's done, planloop compares the claims in its final message (files written, requests sent, rows changed) against the trace. If a claim has no evidence, the model is told exactly which one and gets one more turn. The run ends `done` or `unproven`, never a false done.
- Measure it once, on a budget agreed in advance (see "Measuring"), against the plain loop before it's switched on by default.

## 9. Talking to the person, and being woken

**How others do it:**

- **OpenClaw** and **Hermes** run cron inside their gateway and deliver results to a channel.
- **Hermes** gives each cron run a fresh agent with the job's skills attached.
- **OpenClaw** has a heartbeat for periodic checks in the main session.

([OpenClaw automation FAQ](https://docs.openclaw.ai/help/faq/skills-and-automation), [Hermes cron](https://hermesagent.com/docs/user-guide/features/cron))

**planloop today:** `user.ask` and `user.notify` are built (#24). Approvals come from exeat.

**planloop should:**

- Leave the clock to cronloop: a cronloop job posts a message into a planloop session through the socket API (cronloop M13 becomes "post a message", not "run a planloop job").
- Add channels (messages, the menu-bar app) later, on top of planloopd's existing event stream.

## What changes, at a glance

| Today | Proposed |
|---|---|
| Plan enforced on every run | Plain loop; the plan is a tool the model may use |
| Evidence checked on every step | Evidence checked once, when the model says it's done |
| Whole conversation re-sent | Token budget, tool-output clearing, compaction, memory flush |
| No caching | Fixed prefix, appended changes, cache breakpoints |
| One model per run | Model roles (`main`, `aux`, `subagent`, `planner`), OpenClaw-style fallback |
| Conversations | Sessions keyed by where a message came from, with resets and search |
| `exeat.run` only | Plus a `delegate` tool for in-process subagents |
| Musterbook on request | Plus a memory snapshot at session start and skills by name |

What stays: the daemon and its socket API, conversations and traces, MCP tools and tool sets, `user.ask` and `user.notify`, exeat for keys, sandboxing and approvals, and the plan file the person can read and edit.

## Proposed order

1. **Plain loop by default, plan as a tool.** Small, and it removes the cost of the enforced loop at once.
2. **Context management and caching.** The largest saving, and what lets a session run for days.
3. **Model roles.** `aux` first, for compaction, then `subagent` and `planner`.
4. **Sessions keyed by source**, with search.
5. **Delegation.**
6. **Memory snapshot and skills by name.**
7. **Done check**, after a measured comparison.

Each step is a PR with tests, as before. Steps 1 to 3 need no new piece outside planloop.

## Measuring

The December 12 benchmarks cost about $98, mostly on runs that repeated what was already clear. From now on:

1. **Budget first.** Estimate the cost with the evals' `estimate` command, and agree a dollar figure with Todd before anything runs.
2. **Small first.** One repeat per task, with the setups compared on the same tasks. Add repeats only if the answer is unclear.
3. **Default per-run limits** (80 model calls, 150k tokens). A run that needs more has already failed.
4. **Stop on refusal.** The driver stops at the first provider refusal (402) or error burst. exeat's daily cost cap is the backstop.

The first measurement worth paying for: the plain loop against the plain loop plus the done check, on ten hard tasks, through OpenRouter.

## Open questions for Todd

- What the personal agent should do first, day to day (morning brief, inbox, errands, code). That decides whether sessions or delegation comes sooner.
- Which channel comes first: the menu-bar app, or a messaging channel.
- Whether planloop keeps its name now that plans are optional.
