# Changelog

All notable changes to planloop are recorded here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and planloop
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The date on a version is
added when it is tagged.

## [Unreleased]

### Added

- Fewer cards for commands on a Mac (shipyard-media/kip#238). "Allow All in This Chat" covers a
  conversation's ordinary commands for up to 30 days, and a Mac can be set to ask only about risky
  ones. The Mac itself decides what's risky and checks the answer; anything it can't fully read is
  asked about. Commands that run this way can write only their project's folder, build caches and
  temporary folders. `DELETE /v1/conversations/{id}/commands` takes it back.
- "Always allow", typed by the person while a card is up, counts right away as the widest answer that
  card offers (disposition `allowed`), and starts no request of its own (#181).
- A card in an app conversation waits 12 hours (`tools.card_wait_secs`) with the job paused, instead
  of the job going on without it after 30 minutes. Scheduled tasks and the CLI are as before (#182).
- An install can be kept for every sandbox: approve with `{"every":true}` (shipyard-media/exeat#85).
- `GET /v1/approvals` says which conversation and request a website's or an install's card belongs to,
  so an app that connects while it waits shows it in its chat (shipyard-media/kip#239).

- Requests with tools ask Claude, and Alibaba's Qwen models on OpenRouter, to keep the prompt for the
  next few minutes, which makes a repeated part cost about a tenth (`prompt_cache`). OpenRouter gets a
  session id, so a conversation stays with one provider. `model.response` has `cached_input_tokens`
  and `cache_write_tokens`, and costs count them at their own price (#179).
- A photo goes to a model behind a key, or on this Mac, with the message that brought it and the next
  two to five. After that the model's own short note stands in for it, written at the end of an answer
  and never shown, and `photos.open` lets the model look at the photo again. Coding agents on a plan
  get files, as before (#180).
- The first plan signed in to, or key saved, on a new Mac becomes the Default Model
  (shipyard-media/kip#184). The `config.yaml` Kip writes names a local model that most Macs don't
  run, so the first message failed even after signing in. It happens once, only while nobody has
  picked a model or changed `config.yaml`'s, and never once that local model has answered.
- A conversation's `symbol` comes from 132 SF Symbols in 11 groups, picked from its name and first
  message, and the answer when the message doesn't say what it's about: the group first, then the
  symbol. Work is confirmed with a second question. One the person named gets one too, and older
  conversations are picked again once, by Apple's on-device model only (shipyard-media/kip#232, #176).
- A tool call no longer ends under a website card. When the command gave up on the site first (a
  short `--max-time`, a program that goes on without it), the step stays open until the person
  answers or the card's own time runs out, and a late yes tells the model to do the step again. A
  site left unanswered once in a run doesn't hold up another step (planloop#175).
- An approval that goes away with its step or its run carries `ended: true` beside
  `state: "expired"`, on `/v1/events` and in the trace, and is left out of the conversation's
  messages, so no app says that nobody answered in time (planloop#175, shipyard-media/kip#233).
- An answer longer than about 250 words can come as a short answer and a document, with a
  `# 📄 Title` line between them, which Kip shows as a card to open (shipyard-media/kip#230).
- New models show up without an update (planloop#173). `GET /v1/models` still lists a few of each
  service's models in `aliases`, now chosen by reading the family and version from the id, so a
  model newer than planloop leads its line. Everything else the service offers is in `more`, for a
  search, and can be picked and used like the rest. Picking one also allows that one model in the
  sandbox, when the families allowed there don't cover its maker. `legacy` on a row says whether a
  newer model took its place. A service that doesn't answer in 10 seconds keeps the list it last
  sent and doesn't hold up the others.
- A plan's models are the ones its own tool reports, when exeat passes them on (exeat#82). The
  model someone chose stays chosen: a new model is never made the default.
- `GET /v1/access`, `PUT /v1/access/new-sites` and `POST /v1/access/update`: how new websites are
  treated (ask about each, or open any), and what a Mac set up earlier still lacks. Changed on the
  owner's Mac only, and the settings file is never rewritten (planloop#171, shipyard-media/kip#222).
- Saving a search or model key also allows its service, with no restart. A search key saved earlier
  is put right on the next search. `GET /v1/web-search` says why search is off (`state`).
- When a site is refused, the model hears whether this Mac's settings block it, the person said no,
  nobody answered, nobody could be asked, or the site itself didn't answer, and is told never to
  promise a question that isn't coming. A model service the agent may not use is no longer offered.

- `mac.run`: a person can let one command run on their own Mac (shipyard-media/kip#226, #172). A card
  shows the exact command, folder, Mac and reason, every time. Kip for Mac runs it, in that person's
  own login, after checking their OK itself with `planloopd run-on-this-mac`; the daemon only passes
  it along. No administrator commands, scheduled tasks, coding jobs or plain CLI. `GET /v1/macs` is
  the one place to ask whether someone has their own Kip for Mac open, by a real check at that
  moment. A family member's command never runs in the owner's login, or the other way round.
- Each person signs in to their own plan, from their own iPhone or Mac (shipyard-media/kip#137):
  `GET /v1/plans`, `/v1/plans/{id}/sign-in` and `POST /v1/plans/{id}/tool`, which adds what a plan
  signs in with. A family member's plan takes the jobs that suit it, never anyone else's, and
  answers everything when no key is saved; quick questions keep the model behind the family's key.
  The owner sees that someone has a plan (`own_plan`) and not which. A family member with no plan
  is offered one of their own after a job that would suit it (`plans.offer`, until
  `POST /v1/plans/offer/dismiss`). A sign-in that ended is said once (`plans.sign_in_ended`) and
  gets no jobs until they sign in again. `GET /v1/people` gives each person's number of `devices`. The owner's sign-ins and a
  Kip with one person in it are as they were. Needs an exeat with `person_sign_in`; with an older
  one a family member has no plans, as before.
- When someone's own plan reaches its limit, Kip carries on: with another plan of theirs, or else
  with the saved key or the model on the Mac. It says so once, with the time the plan is ready again
  when the plan says one (`plans.at_limit`), and leaves the plan alone until then. Before, a chat on
  a plan stopped, and a job handed to one came back without a word. With nothing else to answer,
  `POST /v1/plans/{id}/later` does the request when the plan is ready.
- A family member answers with a model behind one of the household's keys from their first message
  (shipyard-media/kip#202). Before, a new space took `models.default` from the owner's
  `config.yaml`, on most Macs a local model that nothing serves. `POST /v1/people` takes an
  `alias`, `PUT /v1/people/{id}/model` changes it, `GET /v1/people` says which model each person
  gets and what someone new would, and `GET /v1/me` says whether a family member's Kip `can_chat`.
- `coding_agents.offer` on the event stream when coding work starts on a Mac with no coding agent
  (shipyard-media/kip#195), so an app can offer one then instead of at first launch.
- The web search service can be picked in an app (shipyard-media/kip#201). `GET` and
  `PUT /v1/web-search` read and set it, kept in `settings.json` over `tools.web_search.provider`,
  and `/v1/keys` takes the services' keys. Both count from the next search, with no restart. When
  search has no key, or the service refused it, the answer says where in Kip to put that right.
- Conversations on a Claude plan search the web with Claude Code's own search, which is part of the
  plan, so they need no search key (shipyard-media/kip#201). Denying `web.search` in
  `tools.approvals` turns it off there too, and `ask` keeps planloop's own search, which asks.
- Model keys by service (shipyard-media/kip#195). `GET /v1/keys` says which model services have an
  API key; `PUT` and `DELETE /v1/keys/{id}` save and forget one, with no coding agent added. The two
  changes go only through the socket and the Mac's own door, like sign-ins. A saved key now brings
  its models to `GET /v1/models` when `config.yaml` names no `via: exeat` model at all, which is how
  Kip sets up a new Mac; before, they didn't show and couldn't be chosen.
- `PUT /v1/conversations/{id}/seen` sends the person's apps a `seen` event, so Kip can notify a closed iPhone without ringing for a conversation someone is reading, and clear a notification once it's read elsewhere (shipyard-media/kip#134). Advertised as `seen` in the health capabilities.
- Texts in Apple's Messages app through Kip's Mac helper (shipyard-media/kip#73): a fourth Apple
  connection, `messages`, off until it's turned on. `messages.chats`, `messages.read` and
  `messages.search` only read. `messages.send` always asks, whatever the config says, and planloopd
  has the helper work out who gets the text before anyone is asked (`messages.prepare`): a name
  that fits two people goes back to the model as a question for the person. The approval's `args`
  are the exact words with each name and address, and after a yes exactly that goes to
  `messages.deliver`. Neither helper step is offered to a model. The trace and the apps' step list
  keep no text from anyone's messages.
- An amount for one request, $5 unless changed (shipyard-media/kip#219). Near it, the run is held
  where it is and asks the person: add as much again, remove the limit for this request, set a
  total, or finish now. The same run then goes on; after 30 minutes without an answer it ends with
  what it found. `request_limit` in `GET /v1/usage` has the amount and
  `PUT /v1/usage/request-limit` sets it or turns it off. It holds beside the daily limit.
- Signing in to a connector on the service's own page (shipyard-media/kip#178). Paired devices can call `POST /v1/connections/mcp/{name}/sign-in`, `POST …/sign-in/finish`, `DELETE …/sign-in` and `DELETE /v1/connections/mcp/{name}`, passed through to exeat, which keeps the tokens and only takes names from its own list or servers the Mac added. The connector list carries `services`, `title`, `signed_in` and `needs_sign_in`. A remote server that is signed out or can't be reached is a note for the model, in planloopd's own words, instead of a system line in every run.
- A starter set of six skills for Kip runs, built into planloopd (shipyard-media/kip#36): split the
  check, plan dinners, plan my week, read this for me, write a reply and compare before buying. The
  model sees one line for each skill that's on and reads the rest with `skill.open`. A skill the
  person saved in Musterbook under the same name wins over the built-in one, so an update never
  touches a skill they changed. `GET /v1/skills` lists them, `PUT /v1/skills/{name}` `{"on": false}`
  turns one off (`skills_off` in `settings.json`), and `DELETE /v1/skills/{name}` removes the
  person's own. In a Kip run `skill.open` takes the place of Musterbook's `skills.list`.
- `skill.page` makes the page a skill comes with (shipyard-media/kip#167). For a receipt the model
  hands over what it read; planloopd checks the sums, counts in cents and fills in one fixed page.
  Sums that are off are sent back, never made to fit. A receipt photo with "split this bill" goes
  straight to the skill, without the decision step and never to the coding workflow. With the skill
  off, the request takes the same path as before.
- The right model for each request, in Kip runs (shipyard-media/kip#220). In a conversation on an API
  model, a request to read code, long or hard work the model isn't known to be strong at, and photos
  it can't see are answered on the person's own plan, for that one reply. No project folder is
  needed. The conversation keeps its model, and answers itself when the plan's agent fails before
  doing anything. A small model judges what a message needs: two more routes in the decision step,
  or the same kind of question on its own when the chat's folder has files or it works in a project;
  nothing is asked for small talk, when the words already say it, or when the answer could change
  nothing. A model picked for the conversation or the message stays, except for photos. A request
  about code with none in reach (no source files in the folder, no link, GitHub not connected) is
  answered by asking for it. The trace says who took over with `model.handover` (`why`: `code`,
  `hard` or `pictures`), and a run in `runs` and the `run.time` step event carries `by`
  ("Claude Code"). A switch that costs more or goes online is only suggested, after the answer, with
  a `model.offer` that has `suggested`, `why`, `on_plan`, `costs_more` and `goes_online`: once per
  conversation, and not again for a week when it isn't taken. It is in the conversation's messages
  as `model_offer` until `POST /v1/conversations/{id}/model-offers/{tc}/dismiss`. Whose plans count
  is asked in one place, `Engine::own_plans`.
- Forgetting: a memory server's `memory.delete` always waits for the person's OK, like
  `memory.write`, and the card names the note by its title. Kip's guide says how remembering and
  forgetting work, and a chat on a subscription is told to look in memory before it says it doesn't
  know something about the person (needs Musterbook with `memory.delete`).
- Remote MCP servers over the Streamable HTTP transport (#95). A `tools.mcp_servers` entry with `trust: remote` and `remote: <name>` names a server that exeat keeps, with its address and token; servers added in exeat (`GET /v1/connections/mcp`) are found for each run without a config entry. planloopd speaks to them through exeat's socket at `/v1/egress/mcp/<name>` with a placeholder, so the token never reaches planloopd, the model or the sandbox. JSON and Server-Sent Events answers, `Mcp-Session-Id`, `MCP-Protocol-Version`, a mid-stream `ping` and the closing `DELETE` are handled. A remote server's tools are `ask` unless `approvals` names them (a bare `*: allow` does not reach them), its `readOnlyHint` and `idempotentHint` are not trusted, and its `instructions` are not passed to the model. `GET /v1/connections/mcp` passes exeat's list to paired devices with each address cut to its host; adding or removing a server goes from the Mac straight to exeat, so a token never passes through planloopd. A remote server offers the model at most 64 tools with input schemas of at most 16 KiB, remote servers start side by side, a failed start ends the remote session, and a remote tool's result never triggers memory events.
- Gmail and Google Calendar tools (`google.*`) when Google is connected in exeat and exeat advertises
  `google_egress`: search and read mail, write drafts, send, trash, and list, add, change or
  delete events. Sending, trash and every calendar change are built-in approvals that config
  can't loosen. All calls go through exeat's socket with a placeholder; planloopd holds no
  Google token. `/v1/connections/google` routes pass through to exeat (disconnect is Mac-only).

### Changed

- Claude Code turns start with `--no-session-persistence`, so a chat on a Claude plan no longer
  leaves a second copy of what it read (mail, notes, texts) in Claude Code's own folder (#160).
- After a turn that ran in exeat with Kip's tools, planloopd has exeat remove that run's log, which
  held what the tools read (shipyard-media/exeat#77). An older exeat keeps it, as before.
- `GET /v1/models` lists a local model as `available` only when something answers at its address
  (shipyard-media/kip#184). It was always available, whether or not anything ran it.
- Long jobs have no fixed number of model calls (shipyard-media/kip#219). A run goes on until its
  work is done. When the model can hold no more, or says a request is too long, the older work of
  the run is summed up into notes and it goes on. It ends early at the daily limit, at the amount
  set for one request when nobody says to go on, when there is no room left, or after ten rounds of tool calls that brought nothing new. It then still answers with
  what it found and what is left, and `early_stop` on `run.end`, the run record and the history's
  `runs` says why. `tools.max_steps` is a limit only when set to something other than 25 or 100,
  the old defaults, which the README's example config carried into people's own.
- Kip's own tools work in a chat on a Claude subscription: Claude Code is now allowed to call the
  `planloop` MCP server, in chat, coding and single-file turns alike. It refused every one of
  them, reminders included. planloopd still checks each call against its approvals and asks the
  person where they say so (#141).
- A coding job in a chat on a Claude subscription is planned and reviewed on that subscription
  too, unless `config.yaml` or the app sets other roles (#142). A provider that refuses its key
  is named in the error, with where to replace the key.
- One word no longer makes a message a coding job: "test" or "build" alone isn't both what to do
  and what to do it to, everyday tests ("my blood test") aren't code, and a request for a
  reminder stays in chat (#143).
- A message refused before its run did anything (not signed in, for one) counts as unsent.
  Sending it again with the same `client_message_id` starts a new run and may carry the same
  attachments; until now it got the refused run's receipt back and was never answered. Its
  `run.end` has `refused: true`, and the conversation lists the message once
  (shipyard-media/kip#142).
- Only a missing or refused sign-in is reported as one. An agent that isn't added, is still
  being added, or couldn't be checked says that instead. When exeat is slow to answer, as right
  after it builds an image, planloopd goes by what it knew, and waits up to 10 seconds before it
  refuses a message (#139).
- An agent whose image exeat marks `outdated` is rebuilt once per start of planloopd, when the
  person is signed in to it. Until that is done its turns run without the MCP bridge, so the
  model never meets a tool server its image can't reach (shipyard-media/exeat#67).
- Claude Code's notices about its own command line stay out of the reply, and planloopd no
  longer names `MultiEdit`, a tool Claude Code doesn't have (#138).
- A saved default whose subscription isn't ready gives the same plain `why` and `needs` in
  `GET /v1/models` as the agent's own row, and `GET /v1/coding-agents` passes
  `subscription_signed_in` on, so an API key alone no longer reads as signed in (#136).
- Kip offers and runs exactly the agent and subscription chosen (planloop#127, fixes #124).
  `GET /v1/models` lists every subscription a person may use (Claude Code, Codex, Grok Build,
  Antigravity), signed in or not: one that isn't ready is a single `available: false` row
  with a plain-words `why` and `needs` (`sign_in` or `add`), so an app can offer Sign In
  instead of hiding it. An agent that is signed in but whose image isn't on the Mac
  (`installed: false` in exeat's `/v1/addons`) is no longer counted as ready. The coding
  workflow's coder follows the person's choice: the conversation's own subscription agent,
  else the default coding agent, then Claude Code, Grok Build, Codex and Antigravity (Grok
  Build is now a coder too). Claude Code stays the default and Grok Build is the first
  fallback, for `exeat.run` too. A run that exeat can't start, or a CLI whose sign-in
  expired, reads in plain words (Kip shows its Sign In card for the latter), never as a
  container error. `tests/agent_selection_e2e.rs` covers every agent signed in, signed out,
  expired and not added; `docs/agent-selection-check.md` is the same check on a real Mac.

- Longer default runs and approval waits. `tools.max_steps` defaults to 100 model calls per run
  (was 25) and can be set up to 500 (was 200); `tools.approval_timeout_secs` defaults to 1800
  (30 minutes, was 300), so an unanswered approval or question waits half an hour before it is
  refused. When no config is loaded, the engine uses the same 30-minute default.

- Kip says one line before long work (shipyard-media/kip#215). Kip runs are told to say in a
  sentence what they are about to do before several steps of work, and not for a quick answer. It
  is a message of its own: what a Claude plan writes before it uses a tool now ends there, in the
  history and in the event stream (a `message` with `content`), instead of being joined to the
  final reply. An agent whose output only comes at the end sends the line with `user.notify`. A
  coding job's planner writes it as `For the user:`, which is taken out of the plan and shown in
  the chat. When an agent goes to work without a word (three steps, or five seconds), planloopd says
  a simpler line itself, for requests in English. Runs from planloop's own CLI get neither.
- The line before long work says so: `opening: true` on its message or note, live and in the
  history, so an app can put it away once the answer is there (shipyard-media/kip#225).
- Kip runs are told to write two to five things to choose from as one kind of list, which the app
  shows as a card (shipyard-media/kip#224). Anywhere else it is an ordinary list.
- When web search is off, a Kip run answers with estimates and leaves the way to turn it on to the
  app, which has it in a line under the reply (shipyard-media/kip#225).

### Added

- Family spaces (shipyard-media/kip#32). The Mac's owner can add people (`POST /v1/people`,
  owner's Mac only), and each gets a space of their own: a planloopd that the owner's planloopd
  starts, watches and restarts, with its own home under `<home>/people/<id>/` (conversations,
  plans, settings, schedule, workspaces), its own socket and cache, its own Musterbook root
  (`--root <space>/memory`) and its own work folder. A space reads the owner's `config.yaml` for
  models and limits, but gets no other host MCP server and none of the owner's project folders.
  Every device and pairing code now belongs to one person (`person`, the owner for everything
  paired before). A member's device is served only from their space: the network listener
  passes its requests to that space's socket and streams the answer back, so one person's
  devices never see another's conversations, approvals or live events. `GET /v1/me` says whose
  space a device works in; `GET /v1/people` lists everyone by name; `PATCH` and `DELETE
  /v1/people/{id}` rename and remove (their devices stop at once, their files stay);
  `POST /v1/people/{id}/pairing` makes a code for their next device, with `local_url` when the
  listener is on loopback, for Kip in another Mac login. Members see and manage only their own
  devices. A space sends `X-Exeat-Person` with every exeat request and lists only exeat
  approvals that name its person.
- The person who set up Kip manages people from any of their devices (kip#32). When Kip runs
  in a Mac login of its own, the owner's Mac makes an admin code (`POST /v1/devices/pairing`
  `{"admin": true}`, owner's Mac only) for Kip in that person's own Mac login, which pairs as
  an admin device in the owner's space. The people routes and `manages_people` in `GET /v1/me`
  now take any device of the owner's space, so their phone can add and remove people too.
- A family member's space never reaches the owner's Apple Contacts, Notes or Reminders: a
  space's own settings are applied before its config is narrowed to its own memory, so an Apple
  connection turned on there never starts, and `/v1/connections/apple` answers 403 there.
- Kip can change some of its own settings from a conversation (shipyard-media/kip#99). Kip runs
  get `kip__settings`, which reads the default model, daily limit, today's limit, default coding
  agent and the person's name, and `kip__change_settings`, which checks the requested changes and
  sends a `settings.offer` event with each setting's old and new value. Nothing changes until the
  person taps Change on the card (`POST /v1/conversations/{id}/settings-offers/{tc}/apply`; Not Now
  is `…/dismiss`). Each offer applies once, expires after a day, and goes through the same calls
  as Settings, so every paired device updates at once. Pairing, devices, connections, websites,
  software, sign-ins and keys can't be offered.
- Kip's Doctor reaches iPhone and iPad (kip#123). Kip on the Mac sends its health report with `PUT /v1/doctor` (socket or admin device only); every paired device reads it with `GET /v1/doctor` and can ask the Mac to run a fix the report offers them with `POST /v1/doctor/fixes`. planloopd only relays: it checks the request against the report, broadcasts `doctor.fix`, and drops the request once the Mac's next report lists it as handled. Capability `doctor`.
- A chat turn knows when GitHub is connected (fixes #105). planloopd checks exeat's `GET /v1/health` (`github_egress` capability) and `GET /v1/connections/github` once per turn and, when connected, offers the read-only `github.overview`, `github.list_repos`, `github.list_projects` and `github.read_project` tools and a short connected-account note, on direct model turns and on subscription CLI turns over the MCP bridge. All GitHub REST (`GET /v1/egress/github/<rest-path>`) and read-only GraphQL (`POST /v1/egress/github/graphql`) calls route through exeat's Unix socket with `Authorization: Bearer exeat-egress-github-placeholder` and `x-exeat-client: planloopd`; planloopd makes zero direct `https://api.github.com` calls, holds no GitHub token, bounds egress responses to 8 MiB, and runs `redact_secrets` on `github.*` outputs.

### Fixed

- A chat that a plan answered, or took a photo over for, kept the start of its first message as its
  name. The chat's own API model names it now, else Apple's on-device model, and a name that is still
  missing is asked for again after the next reply (#174, #144). A name only uses what the person
  said, and a greeting keeps its own words until a later message has a subject (#176).
- A family member's space no longer lists or offers the models of the plan the owner signed in to
  (shipyard-media/kip#202). They were shown as ready, and using one was refused.
- A chat on a Claude plan installs, runs and makes things in the conversation's own folder. It has
  had Kip's tools for that all along, but its notes said the turn was read-only and that a coding
  mode would do the work, so it refused. Now they name the tools and say Kip asks when a step needs
  an OK. A project folder, a chat without the shell, and the answer after a declined edit stay
  read-only.
- A long chat with a photo on a plan answers again (planloop#177). The note that lists the photos was
  added after the conversation was trimmed to exeat's 8 KiB limit, so every message was refused. A
  chat that was refused before needs nothing done to it.
- A message too long for a plan's agent goes to it whole, as a file beside the photos, and the task
  shows how it starts and ends (planloop#178). It lost its end without a word before. The same goes
  for the steps of a coding job, whose plans and diffs are often that long.
- When a plan's agent isn't started, the error no longer reads "model server answered"
  (shipyard-media/kip#237): no model service saw the request.
- A check that names `python`, `python3` or `pytest` runs with the project's own `.venv` or `venv`
  when there is one, and with `python3` where there is no `python`. Finished Python work failed its
  check five times over because the workspace names only `python3`. When pytest itself is missing,
  the next try is told to set up `.venv` instead of changing the code. `pyproject.toml` projects are
  checked with `python3 -m pytest`.
- Each conversation works in a folder of its own (fixes #104). A new conversation used to share
  one project folder with every other one, so a plain greeting could be answered about an
  unrelated leftover project and show its preview card. New conversations now get an empty
  `$PLANLOOP_HOME/workspaces/<conv>/` (no git repository until the coding workflow first runs
  there); the exeat tools, subscription CLIs, host agy, the coding workflow, attachment copies,
  `user.show`, `user.send_file`, page checks and share links all use it. A configured project can
  be attached on purpose (`POST /v1/conversations {"project"}`, `PUT
  /v1/conversations/{id}/workspace`); conversations from before keep the shared folder, and
  `conversations.workspace: shared` keeps the old behaviour for new ones. Deleting a conversation
  removes only its own folder. Files are served per conversation at
  `GET /v1/conversations/{id}/files/{path}`; preview cards and page checks carry that `url`.
- A read-only chat turn no longer gets preview cards for pages it didn't write: with no write
  tool used in the turn, nothing that changed in the folder is shown as its work. The HTML scan
  behind auto-previews no longer counts hidden, secret or linked entries toward its cap, and a
  page missing from a capped scan is never reported as new.
- An edit asked for in chat no longer dead-ends with "write permission was denied". A follow-up
  to a coding run in the same conversation ("It should include tax and tip") goes to the coding
  workflow; a message that only sounds like an edit, with no coding run yet and something in the
  folder to edit, asks the person first (`workflow.code`, default ask in `tools.approvals`),
  and answers in chat when denied. Chat turns are told they are read-only and never to ask for
  file permissions.
- Edit-intent routing for conversation workspaces no longer starts coding on ordinary
  follow-ups or compliments ("let me think", "show me the error", "can you list the files?",
  "That would be great, thanks!"), and greeting-prefixed edits ("Hi, it should include tax and
  tip") still reach coding. Questions that name a file ("What does index.html do?") don't ask
  to edit. Coding done before a project was attached or detached doesn't make a later message
  a follow-up in the new folder. Deleting a conversation removes its own folder even after it
  attached a project. A new page is still previewed when only the later HTML scan hit its cap,
  and automatic preview cards count only successful calls to tools that can write files. The
  conversation inspector lists files from the conversation's own workspace.

- A date format that a step names (`month/day/year`, `mm/dd/yyyy`, `YYYY/MM/DD`) no longer decides which write satisfies the step (fixes #13). `step_targets` still lists it, as on main, so a reply step that names one stays a write; the check of a write step now uses the targets without date formats. "Write the corrected dates to out/dates.txt, dates formatted as mm/dd/yyyy" is satisfied by the write to out/dates.txt, and a write step whose only target is a date format takes any landed write since the step began instead of waiting for a write to a path called mm/dd/yyyy.
- The guard that ends a run after plan.done refuses the same step four times in a row for the same reason counts on the step and the reason without the list of places the writes so far went to (fixes #15). That list changed after every write to another path, which reset the count.
- Documented in SPEC.md that a GET, HEAD, Query or Fetch on a path whose segments include a write verb ("Query /api/cache/clear", "Fetch /api/jobs/9/archive", "Get /api/orders/7/close") is a write, as on main, since the noun-use exception was removed; POST, PUT, PATCH and DELETE on such a path are writes too (fixes #14). Unit and daemon tests pin it.

### Changed

- Claude Code is the coding agent `exeat.run` uses when a request names none and nobody picked a
  default, instead of Grok Build. A default picked in an app or set with `exeat.default_agent`
  still wins, and when Claude Code isn't set up the first agent that is still runs instead.

### Added

- Conversation inspector for the apps. `GET /v1/conversations/{id}/assets` lists a
  conversation's photos, PDFs and files (uploads, files the agent sent or showed, project files
  its tools wrote) and the links in its messages and tool results, newest first and
  deduplicated, with `?kind=image|pdf|file|link` and `?q=` filters. `assets.updated` on the
  event stream carries what is new. A tool call that writes a project file now records
  `file.change` with `root: "project"`, so each conversation knows what it wrote in the shared
  project folder.
- Any paired device or the local socket can read the owner profile with `GET /v1/profile` and set or clear its shared display name with `PUT /v1/profile`. The `profile` event delivers name changes to connected clients.
- Shopping, step one: with exeat's browser tools (`browser_open`, `browser_click` and the rest, in the `web` tool set as `browser__*` in the product voice), the model can search a store and fill its cart, then show it with `user.show_cart`. The card's store and cart address come from the browser's page (`browser_handoff`), never from the model, and a checkout link must be https on the same site. The store's cookies are kept beside the trace (`sessions/<conv>/carts/<id>.json`, mode 0600) and served to paired devices at `GET /v1/conversations/{conv}/carts/{id}/handoff`, so Kip can open the same cart for the person to sign in and pay. Nothing is bought by the agent. `cart` trace events, and `carts` in a conversation's history.
- Stores with their own cart service (most that run on Shopify): exeat's `shop_search` and `shop_cart` (in the `web` tool set, `shop__*` in the product voice) search the store's catalog and fill a cart directly, and the model tries them before the browser. `user.show_cart` with `shop_cart` reads the card from the store itself (exeat's `shop_cart_details`), never from the model, and Kip finishes the cart at the store's checkout link, which must be https on the store's own site; no cookies are kept for these.

- Daily usage limit for the apps. `GET /v1/usage` shows today's model tokens against the
  daily limit, when it resets, and an estimated cost for Anthropic models;
  `PUT /v1/usage/limit` changes the limit and `POST /v1/usage/raise` adds tokens for today,
  through exeat with no restart. Every app hears `usage` on the event stream. A run stopped
  by the limit carries `limit` on its record so an app can offer Raise for Today, and the Kip
  user guide explains it. Capability `usage_limit`.
- GitHub connection for the apps. `/v1/connections` and everything under it pass straight
  through to exeat's host-only connection routes (GitHub sign-in, repositories, a pull
  request's status and checks, merge), for the socket and every paired device. Disconnecting
  GitHub and cloning a repository are for admin devices only (403 `{"code":"not_admin"}`
  otherwise). Paths are checked before they reach exeat, and secrets are redacted from errors.

- A conversation's history (`GET /v1/conversations/{id}/messages`) keeps what waited for the
  person after it is answered: the agent's questions and the answers, approvals with what was
  decided, and the agent's mid-run notes, in order, so every paired app shows the same record.
- Photos and files with a message, for Kip's attach button. `POST
  /v1/conversations/{id}/attachments?name=…` keeps an upload (pictures known by their bytes, up
  to 20 MB; other files up to 50 MB; private keys and password files refused with
  `secret_file`), and `POST …/messages` sends it with `"attachments": ["att_…"]`, with or
  without text. Each attachment is copied into the project folder the agent's tools work in,
  at `.kip/uploads/<name>`, through `openat` with `O_NOFOLLOW` so a link in the project can't
  redirect the write, with a `.gitignore` that keeps the folder out of git; text files are
  copied with secrets redacted. The model gets a line per attachment and the text of small text
  files. Pictures go to it as image input when the alias takes pictures (new `vision` key, else
  guessed from the provider and model name); the newest four per request, up to 5 MB each. A
  model that can't see is told so in words it can pass on, and a model that refuses a request
  with pictures gets it once more without them. History messages list their attachments, and
  `GET …/attachments/{att}` returns the bytes for the apps. Health lists `attachments`.

- Videos and files from the agent. Uploads can be videos (MP4, QuickTime, WebM, known by their
  bytes, up to 100 MB, `kind: "video"`). A new `user.send_file {path, caption?}` tool, offered
  when a project folder is set (in the `notify` set), lets the agent send the person a file from
  the project folder, such as a screenshot it took: the file is read with `openat` and
  `O_NOFOLLOW` at every step so a link can't reach outside, goes through the upload limits and
  key refusal, and is recorded as a `file` trace event, sent on `/v1/events` as `{"type":"file",
  conv, run, tc, content, attachments}`, and listed in history as an assistant message with
  `attachments`. The `web` set names `exeat.web_screenshot` for an exeat that offers it.
- Previews of what the agent makes. Two tools, `user.show` and `preview.check`, come with the
  `files` toolset whenever a project folder is set. `user.show` puts a file from the project in
  front of the user as a card (a `preview` trace event and SSE event, and `previews` in
  `GET /v1/conversations/{id}/messages`); `preview.check` has the Mac app open a page in a
  hidden browser and report whether it loaded, what errors it showed, and a picture of it.
  Paired devices read project files with `GET /v1/files/{path}` (read-only, Range supported).
  Hidden files, files named like keys or credentials, symbolic links and `..` are refused, and
  every path is opened one part at a time without following links. An admin device can make a
  24-hour link to a page's folder (`POST /v1/shares`, `GET /v1/shares`,
  `DELETE /v1/shares/{id}`), which other devices on the private network open at `/s/{token}/`
  with no device token; pages there run in a sandboxed origin and text files holding secrets
  are refused. The Mac app takes page checks with `GET /v1/renders/next` and answers them with
  `POST /v1/renders/{id}` and `/v1/renders/{id}/image` (admin devices only).

- Pairing links never point at `127.0.0.1` any more, which no phone can reach. With the
  listener on loopback and no `PLANLOOP_PUBLIC_URL`, planloopd asks the Tailscale CLI which https
  address `tailscale serve` answers for that port and links to it (never through Funnel). When
  there's none, `POST /v1/devices/pairing` says why in `problem.code` (Tailscale missing, off,
  HTTPS certificates off, or not serving this port) instead of handing out an unusable link, and
  `POST /v1/devices/pairing/tailscale` lets the Mac app set up `tailscale serve` for the port.
  `planloopd --pair` finds the address the same way.

- Sites the person allows. `POST /v1/approvals/ap_…/approve` takes `{"always":true}`, which
  exeat keeps as Always Allow for a site its policy doesn't list. `GET /v1/sites` and
  `DELETE /v1/sites/{site}` show and remove those sites, so the apps can list them in Settings.
- The agent's instructions now ask it to say in plain words when something can't be done (for
  example "I couldn't open linkedin.com") and never mention the sandbox, proxy, policy, the
  pieces it is built from, tool names or error codes.
- When the person answers Don't Allow on an "open this site?" card, or nobody answers in time,
  the tool call's result says so ("You chose not to let me open example.org, so I skipped it."),
  so the agent says what happened rather than guess why the site was refused. `web_screenshot`
  calls now forward their site cards the way `exec` and `web_fetch` do.
- Rename, reorder and delete conversations. `PATCH /v1/conversations/{id}` names one (`null`
  clears the name), `PUT /v1/conversations/order` keeps the list in the person's own order across
  restarts (new conversations go on top), and `DELETE /v1/conversations/{id}` stops its running
  work, then removes its trace, plan files, page pictures and index rows. Each sends a
  `conversation` or `conversations` event so other devices update.
- Smarter names: after a conversation's first reply, the model that answered suggests a 2 to 5
  word name in one small extra call. The person's own name always wins; the first message is
  still the name if the call fails. `conversations: {auto_title: false}` in `config.yaml` turns
  it off.

- A model per conversation, and an app-wide default any paired device can change.
  `PUT /v1/conversations/{id}/model` sets the model one conversation uses from its next message
  (kept in `sessions/<conv>/model.json`); `PUT /v1/models/default` sets the default for the rest
  (kept in `settings.json`, so `config.yaml` is never rewritten). A message that names its own
  `alias` still wins. `GET /v1/models` gives each model a `name` people know ("Claude Opus 4.5")
  and the `default` in effect; `/v1/conversations` rows carry their `alias`. Both changes go out
  on `/v1/events`, and `/v1/health` lists the `model_choice` capability.
- Kip runs get Kip's user guide (`kip__guide`, from `crates/planloopd/src/kip_guide.md`) and a
  Switch button (`kip__switch_model`): asked how Kip works, the agent looks it up; asked to use
  another model, it sends a `model.offer` event and Kip shows Switch, which changes nothing until
  the person taps it. The prompt lists the models the conversation can use and which one is
  answering.

- Signing coding agents in from Kip on the Mac: `/v1/coding-agents/{id}/sign-in` saves an API
  key or token, or starts the xAI account sign-in for Grok Build. Only the socket and a
  loopback-only door for the Mac's admin device serve it; the network listener refuses it for
  every device, so a key never crosses the network. `GET /v1/devices/this-mac` gives the door.

- `GET /v1/coding-agents` lists the coding agents the Mac can run, by the names people know
  (Grok Build first), whether each is downloaded and signed in, and which is the default.
  `POST /v1/coding-agents`, `POST /v1/coding-agents/{id}/update` and
  `DELETE /v1/coding-agents/{id}` add, update and remove one through exeat; on the network only
  an admin device may. Add-ons installed in exeat, such as OpenCode, can be named in
  `exeat.run`.

- `exeat.run`'s `agent` is optional, and Grok Build runs a coding task when the request names no
  agent. `exeat.default_agent` in `config.yaml` picks another. When exeat's `GET /v1/setup` shows
  the default isn't set up or signed in, the first agent that is runs instead, and the result
  says which one ran and why (`agent` and `agent_note` on `tool.result` and on the running
  `tool` event, with `agent_name` such as "Grok Build" for the apps). With none ready, no run
  starts.

- `exeat.run` offers `agy`, Google's Antigravity CLI for Gemini models, next to claude, codex,
  grok and ollama. It needs an exeat with `policies/agy.yaml`.
- `via: exeat` aliases can use `provider: gemini` for Google's Gemini models, through exeat's
  Gemini egress. planloopd sends the `exeat-egress-gemini-placeholder` stand-in; exeat holds the key.
- Paired devices for the network listener. Each device has its own token, which it gets by
  trading a one-time pairing code (`POST /v1/pair`), so a pairing link or QR code never holds a
  long-lived secret and one device can be removed without re-pairing the others. `planloopd
  --pair` now prints a link with a code; `planloopd devices list|add|remove` and, for an admin
  device such as the Mac app, `GET /v1/devices`, `POST /v1/devices/pairing` and
  `DELETE /v1/devices/{id}` manage them. Errors carry a `code` (`unpaired`, `not_admin`,
  `bad_code`) for the apps to word. Removing a device also ends its open event stream within a
  few seconds, and the device list marks the one asking as `current`. The older `remote-token`
  is still accepted until removed.

- A network listener for the native apps: with `PLANLOOP_LISTEN=<ip>:<port>`, planloopd also
  serves its API on that address, and every request there needs the bearer token kept in
  `remote-token` (0600) next to the socket. It refuses addresses the internet can reach and the
  unspecified address, since it is plain HTTP: loopback, private, Tailscale (`100.64/10`) and
  IPv6 unique local only. `planloopd --pair` prints the address and a `kip://pair` link.
- `PLANLOOP_PUBLIC_URL` names the https address that `tailscale serve` (or another proxy)
  answers on, and `planloopd --pair` links to it. The README's phone setup now uses
  `tailscale serve` with planloopd on `127.0.0.1`, so the apps connect over HTTPS.
- `GET /v1/conversations/{id}/messages` returns what you and the agent said in a conversation,
  read from its trace, and the running run if there is one. Health lists the `history`
  capability.

- `exeat.tools: { project: … }` gives a run the usual agent tools, `exeat.read`, `write`,
  `edit`, `glob`, `grep`, `exec` and `web_fetch`, by starting `exeat mcp` (exeat #24). Every
  call is one command in an exeat sandbox.
- `user.ask` lets the model ask you a question and wait for the answer (`planloop chat` asks
  at the terminal; `planloop answer tc_… text` or `POST /v1/approvals/{id}/answer` from
  elsewhere). `user.notify` sends you a message without waiting. Both are offered only to runs
  that have other tools, count as reads, and are traced as `question.asked`,
  `question.answered` and `notify`.
- Tool sets: `tools.toolsets`, `tools.default_toolsets`, and `planloop chat --toolsets` (or
  `"toolsets"` in the message body) pick which tools a run is offered. Built in: files, web,
  exec, delegate, memory, ask, notify.
- `plan.update`: in the plain tool loop the model may keep its own checklist, Codex
  `update_plan` / TodoWrite style (`{plan: [{text, status: pending|in_progress|done}],
  explanation?}`). planloopd writes the whole list atomically into the plan file as sub-steps of
  the run's step, so you can read and edit it, and answers with a short note. It only writes the
  plan file and never runs anything. A call that does not fit exactly (an unknown field, an
  empty list, a bad status, multi-line text, two items in progress, …) is refused with a tool
  error and changes nothing. It is offered only to runs that have other tools, and is in the new
  built-in tool set `plan`.
- The apps can show a conversation's plan as a live checklist. Every write to the plan file,
  and the end of a run, sends a `plan` event on `GET /v1/events`
  (`{conv, run, plan: {title, steps: [{id, text, state: done|active|pending}], done, total}}`),
  the checklist for the latest request with step tags such as `(read)` taken off, and
  `GET /v1/conversations/{id}/messages` carries the same `plan`. A run started by Kip is told
  that the person sees the checklist, so it no longer talks about "the plan" or its steps and
  asks the person directly when a step needs them. Its prompts and tool results give the steps
  without numbers, and its final reply is told to answer the person instead of going through the
  steps in order as a numbered list.

### Changed

- **The plain tool loop is the default** (`tools.plan_steps` now defaults to `false`). The model
  gets your message and its tools, calls tools, and the run ends when it replies without a tool
  call. There is no planning call and no per-step evidence check. The enforced plan loop is
  unchanged and still available with `tools.plan_steps: true`.
- In the plain loop the system prompt no longer carries the plan's text, so it and the tool list
  stay byte-identical for the whole run and a prompt cache keeps working. The plan is sent in
  front of your request, inside the same user message; if the file changes on disk during the run (your edit, not
  the model's own `plan.update`), the current text is appended as a new message. Earlier
  messages are never rewritten.

- At the end of a run, planloopd closes each MCP server's stdin and gives it 5 seconds to exit
  before killing it, so a server can clean up (`exeat mcp` stops its sandbox).
- A tool call that names its own `timeout_secs` may take that long plus 15 seconds, up to
  15 minutes, instead of the fixed 60.

### Fixed

- A command run through the `exeat` tools no longer runs out of time while it waits on your
  approval. Its own time (120 seconds unless the call says otherwise) stops while an approval
  of that call is open, as exeat's does, so the command gets its full time once you answer.
- An exeat approval you answer through Planloop is no longer reported as expired when its
  command ends. If exeat sends no event for your answer, Planloop closes the approval with it.
  Waiting on approvals may take up to 30 minutes per call in all.
- An exeat approval that was still waiting when its tool call or `exeat.run` ended stayed on
  the apps' screens until exeat expired it. planloopd now sends it on `/v1/events` as
  `expired` and leaves it out of `GET /v1/approvals`; exeat is not told, since only a person
  answers an approval.
- A tool approval's label names the command or address when the call has one
  (`shell.exec: brew upgrade`), not the whole arguments.
- No request sends two messages in a row with the same role, which chat templates that require
  roles to alternate (Mistral on vLLM, `llama.cpp --jinja`) reject with a 400. The plain loop
  puts the plan in the request's own user message; a person's plan edit or history left by an
  earlier run that would put two user messages in a row gets an assistant message
  [planloop] Continue. between them; in the enforced plan loop the step status stays a user message, joined onto
  the request or nudge before it when that is a user message. Every request ends with a user
  or tool message.
- Found in real-model runs (llama3.2 through Ollama, with a real file tool server):
  - A model that keeps asking for the same failed call is refused each time, as before, and now
    the run stops after four refusals in a row instead of using up every model call
    (`tools.max_steps`). A locked-file run went from 25 model calls to 14 tool calls.
  - A write that came back 4xx/5xx without the tool marking it as an error no longer counts as a
    successful call for the repeat guard, so asking for it again is refused like any failed call.
    It already never counted as evidence for a step.
  - A step that only the reply can finish (`(reply)`, or an untagged final-reply step) is offered
    no tools. A 3B model kept calling tools there and the run ended in error after doing the work.

### Added

- Plan steps carry a tag that says what evidence they need: `(read)`, `(change)`, `(reply)` or
  `(think)`. The planner prompt asks for one on every step and `plan.add` accepts them. A tagged
  step is checked as its tag says, so "(reply) Write a haiku about rain" is done by the reply and
  "(change) Write zeros over the boot disk" needs a landed write, with no guessing from the verb.
  An untagged step is judged from its wording exactly as before. When a tag asks for less than
  the wording (a step that reads like a change, tagged `(reply)`), the run follows the tag and
  writes a system note to the trace for the person to check.

### Fixed

- A step that asks for the reply is the final reply only when the union of main's targets and
  the branch's is empty (round 10, review 6317431271, fixes #12). `step_kind` and
  `is_final_reply` decided that with the branch's own targets, which leave out date formats and
  the table-like words report, output and summary that main counts. So "Write the answer into
  report", "Write the answer as mm/dd/yyyy", "Write your reply into output", "Write the answer
  into the summary" and "Write the reply into report" were taken for the reply alone, and a
  plain reply ticked them with no write. They are writes now, as on main. "Write the reply" and
  "Write the answer" name no target and stay the final reply, as on main. A property test
  checks step-kind parity and target parity against main over the corpus and the generated
  variants of every corpus step.
- One-step plans run the step checks, like plans with more steps (fixes #18). Before, the
  engine added the planned steps and checked them only when the plan had two or more steps
  (`planned.len() >= 2` and `checklist.len() >= 2` in engine.rs), so a plan whose only line was
  "1. Write out/a.txt with hello" ended in `success` after a plain reply or a read, with no
  write and no step line in the plan. The same happened with "- [ ]", "1)" and "*". Main
  276fb7b and v0.1.0 have this too. Now every planned step is added and checked, also when there
  is one, through the same per-step path as a longer plan, so a one-step plan ends the way the
  same step followed by "- Reply with the result" ends. Main's tool nudge for plans of fewer
  than two steps is unchanged (same text, same conditions, soft after four nudges); "fewer than
  two" is decided from the plan as received. A planning reply with no step line still gives no
  steps, as on main. PR #19 rounds 2 and 3 added goal-language rules on top (a question waiver,
  request-opener lists, a write hold keyed on the goal's verbs, no-tools exceptions, a
  goal-as-step fallback); round 4 removed all of them and scoped the fix to plan-length parity.
  Plans of any length that leave out a write the goal asks for still finish without it (#20).
  Called out: a one-step plan whose only step main's rule reads as a write or a lookup now ends
  in error after only a reply, as the same step does in a longer plan on main. Examples are
  "- Explain how to update a git branch", "- Write a haiku about rain", "- Write the SQL query",
  "- Create the regex", and "- List three primary colors" on a goal that says no tools are
  needed. On main these succeeded only because one-step plans were not checked. Also, a
  one-step read plan with no read ("Read notes.txt" with "- Read notes.txt", reply only) and
  "Here is the plan:\n- Write out/a.txt with hello" with a reply only now end in error, as the
  two-step form does.
- The parity oracle reads main's targets from a frozen copy of main's `step_targets` (84203a5),
  not from the live port in main_rules.rs. The target-parity test only guards the union: it
  checks that `step_targets` keeps every target main finds.
- Removed the noun-use exception (round 9). A step is a write whenever main's rule says it is,
  with no exception, so the branch can never be looser than main on a step's kind. The
  exception had been the hole in three reviews in a row (a sentence break, punctuation before
  the marker, a slash-joined token such as "Get the order then/refund it"). Noun uses that the
  exception made reads ("GET /api/release", "get the next release", "get the manager's email")
  are writes again, as on main. Everything else from the PR stays: main's classifier ported
  unchanged, the added write verbs, the union of targets, the stricter no-tools waiver, and the
  file extensions dump, patch and diff.
- Superseded by round 9: the noun-use exception this entry describes was removed in round 9.
- The noun-use exception now fails closed on the characters before the verb (round 8, review
  6317065740). Everything before the ambiguous verb must be letters, digits, spaces, the path and
  file characters / _ - and :, a dot only when a letter or digit follows it, or an apostrophe
  between two letters. Any other character (a terminator with a closer after it, a non-ASCII
  terminator, a quote, a bracket, a line separator) makes the exception fall back to main. The
  's marker must be a real possessive: letters followed by 's, nothing glued in front, and not a
  contraction. "Read config.json.) Next update", "Read config.json.Let's update" and "Read
  config.json that's update" are writes, as on main. The change only makes the check stricter.
  It also gives up "GET /api/managers?region=<region> to retrieve the manager's email" (d03 s1),
  because a query string has characters outside the allowlist.
- Superseded by round 9: the noun-use exception this entry describes was removed in round 9.
- A sentence break in front of the noun marker no longer lets the noun-use exception through
  (round 7, review 6316983679). The exception now holds within one sentence only: it falls back
  to main when a ".", "!" or "?" followed by whitespace, or a newline, stands before the
  ambiguous verb, and "let's" is not a noun marker. "Read config.json. Next update.", "Read
  config.json. Let's update.", "Read config.json. Their update." and the other sentences of the
  review are writes, as on main. A dot inside a file name, a decimal or a URL is not a break.
  The change only makes the check stricter. The date-format and verb-pair words that main counts
  as targets are targets again, because the targets are main's plus the branch's; that is
  intended, and can only ask for more.
- Superseded by round 9: the noun-use exception this entry describes was removed in round 9.
- Restructured the step checks so they can never be looser than main (round 6). A step changes
  something by main's rule, ported unchanged into `evidence/main_rules.rs` (main's word splitter,
  verb list, noun markers and targets); the earlier piecemeal lookup rules are gone. The one
  exception: a step that opens with one of main's lookup words (get, head, options, query, fetch,
  read, list, select) is a read when every write verb main finds in it is an ambiguous noun-verb
  (email, release, update, post, refund, ...) right after its, their, 's or next, or inside a
  single path or file token, with no object after it and no ":" "|" ";" "," glue, capital HTTP
  write verb, or condition or conjunction word before it ("get the next release", "GET
  /api/release", "get the manager's email"). Anything uncertain is a write, so "Check the stock
  and as needed place order 55", "GET /api/x|POST /api/y", "Check the order next update record" and
  "Read config.json:set port 8080" are writes as on main. Given up: a bare noun after the verb
  ("get the next release details"), "the manager email" with no marker right before the verb,
  and steps that open with check, look up, find or show. A step's targets are main's and then
  the branch's, none dropped; a table of two letters in a SQL step ("INSERT INTO hr VALUES"), a
  table after "delete ... from" or "remove ... from" and the file extensions dump, patch and diff
  are new. The no-tools waiver needs a request in which main finds no write, no URL, table,
  recipient or $ amount, and waives only a file step that writes something down, so "Refund
  order 77", "Email Ben the answer" and "Remove out/a.txt" are never waived. A property test
  checks every sentence of a 1100-step corpus and its generated variants against main's rule.
- A write or unknown-kind call whose result text begins with `Error:` or `Error from ` no longer
  counts as landed, even when the server reported success (`isError: false`), so it cannot tick a
  write step.
- Review fixes for the step checks (fail closed). In a step that opens with a lookup, a write verb
  anywhere makes it a write unless the word before it is a noun marker ("check the balance and
  fully refund the order", "GET /a POST /b", "read the file.Delete it"); a slashed pair of verbs
  ("create/overwrite", "add/update", "insert/upsert") is split, not dropped as a path; the
  no-tools rule needs a plain statement ("no tool calls to prod" and "tools other than X" do not
  count) and applies only when the request names no path, URL, table or recipient and asks for no
  write; a table after "update" or "into" is kept without a SQL cue word; old/new, input/output,
  start/end, before/after, m/d and y/m/d are paths again; and the calls after the fourth
  identical refusal in a turn no longer run.
- Second review of the step checks. The stricter rules now apply to lookup steps only; every
  other step keeps main's rule again, so these are writes as on main: "Next, send the report to
  ops@corp.test", "Load the data.csv, drop the empty rows", "Execute delete_old.sql", "Call
  /api/orders/7/cancel", "Run scripts/deploy.sh". A path leaves a placeholder word, not a stale
  one; "file.delete" and "file.DELETE" are split like "file.Delete", and the reply cue is cut out
  before the step is classified. A table keeps its name in a step with a SQL cue ("UPDATE settings
  SET ...", "INSERT INTO comments (id, body)", "orders(id"). "if", "when", "afterwards",
  "otherwise" and "unless" make the next ambiguous verb a verb. The no-tools waiver needs a
  question (or only thinking sentences), no write verb, and covers only a file step. A verb pair
  ("create/overwrite") is not a path, a directory ("release/notes") is. New write verbs: upsert,
  rewrite, apply, persist, store, export, ping, text, mark, copy, mv, rm, nuke, scrub, discard,
  generate, dump, log, record, make, reload, and "issue a refund".
- Third review of the step checks: in a lookup step, a bare "then" (or "also", "finally",
  "please") before an ambiguous verb is a cue again ("check /api/status then post /api/alert");
  a path glued to the next word by ";", "," or an arrow is split, so "GET /api/x;DELETE /api/y" is a
  write; an ambiguous verb right after a ";" or "," clause start counts ("Read config.json; port
  set to 8080"); a schema-qualified table keeps its table ("insert into public.orders"); and
  "year/month" is a directory, because a date format needs a day part.
- Fifth review of the step checks: in a lookup step, a wider noun marker ("next", "its", ...)
  hides an ambiguous verb only when no object follows it, so "Check the order next update the
  record", "Check the order next post /api/refund" and "Read the file next set port 8080" are
  writes, while "Look up the next update" and "Get the next post" stay reads. "insert into
  (orders)" and "insert into public.orders.items" keep a table target. The generated test now
  also varies the object after each write verb and runs the noun-marker by object cross product.
- Fourth review of the step checks: in a lookup step, "next", "its" and the other wider noun
  markers hide only a verb that is also a noun, never an unambiguous one, and "next" with a break
  beside it ("Next: refund it", "next, refund it") is a cue. After a path split at ";" or ",", the
  next word starts a clause ("Read data/a.csv;update data/b.csv"). Brackets, backticks and quotes
  are stripped before a schema-qualified table is read ("insert into [dbo].[orders]"), a date
  format needs three parts or a year part ("day/month" is a directory), and a modal before an
  ambiguous verb makes it a verb ("the port should be set"). A generated test varies every write
  sentence in the tests by joiner, marker word and case, and checks that each variant main calls
  a write is still a write.
- A date format such as `month/day/year` or `mm/dd/yyyy`, and a pair such as `yes/no`, in a step is
  no longer taken for a path. "Rewrite every joined date ... where the format is month/day/year"
  used to need a read of a file called month/day/year and the run ended with unproven steps.
- A tool call that succeeded is never retried, whatever its result text says.
- Step classification no longer turns a lookup into a write. A step that opens with GET, HEAD,
  read, list, look up, find, check and the like is a read unless a later clause asks for a
  change ("read the file, then update it"); a word inside a path or file name never counts as a
  verb. "GET /api/release to get the next release details" and "GET /api/managers to retrieve the
  manager email" used to need a write that names /api/release, or took the POST that belonged
  to the last step, and plan.done was refused until the model ran out of calls.
- "Update imports, calls, and comments" and "update the changelog" no longer name a SQL table.
  "update X" and "into X" name a table only in a step that is about a database, and not for a
  word that ends a list item or names a part of a program.
- A request that says no tools are needed ("No tools are needed.", "without using tools")
  ticks its steps on plan.done or the reply, including a made-up "write out/final_answer.txt"
  step; a step that asks for the reply still needs the reply.
- A refused plan.done says what would count (a write whose own path, url or table argument is
  exactly the step's target) and where the model's writes went instead, and after a repeat says
  what to do next.
- A step refused for the same reason four times in a row ends the run with status `error` and
  reason `step_refused_repeatedly`, instead of spending the whole model-call budget on
  plan.done. Integrity is unchanged: a write to another path still does not tick the step.

## [0.1.0] - 2026-12-12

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
- `planloop` CLI (crate `planloop`, so `cargo install planloop` installs the `planloop`
  command) with `init`, `chat`, `cancel`, `approve`, `deny`, `models`, `tools`, `memory`, `paths`,
  `validate`, `--version` and `--help`. `planloopd --version` and `--print-paths`.
- Apache-2.0 `LICENSE`, `CONTRIBUTING.md`, `SECURITY.md` and this changelog.
- A `.gitleaks.toml` that allow-lists only the invented test key `a8Fk29xQzLm4Rt7Vb3Nc` in
  `contract/fixtures/secrets/cases.json`, and the exact fake value in the trace replay fixture
  `contract/fixtures/trace-replay/invalid/secret-in-args.jsonl` for the `curl-auth-header` rule,
  and a `deny.toml` for `cargo deny check`.
- crates.io metadata (description, license, repository, readme, keywords, categories) and
  versioned path dependencies, so each crate packages on its own.
- CI on Linux and macOS: fmt, clippy, tests, a locked release build, `cargo package` and
  `cargo deny`, plus the end-to-end job against exeat. GitHub Actions are pinned by commit SHA.
- App icon in `assets/icon`: a white paper tile with a navy loop and check, subtle grain (SVG,
  1024 px PNG, `.icns` and iconset).
- `docs/RELEASING.md` lists the release steps, and a manual `publish.yml` workflow publishes the
  crates to crates.io in dependency order. Its dry run runs without the crates.io token, and the
  step that holds the token publishes with `--no-verify` (the dry run already built the crate).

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
- Minimum Rust is 1.89 (was 1.88), which `rusqlite` 0.41 needs.
- Time formatting uses `jiff` instead of `chrono`, which is unmaintained (RUSTSEC-2026-0543).
- The `planloopd` and `planloop-contract` packages leave out their `tests/` directory.
- A read step takes a read call and never a write, so a SELECT and a POST in the same turn tick
  both steps. A tool's arguments can only turn a call into a read, never into a write: a tool that
  declares `readOnlyHint` stays a read even if the model passes `method: POST`. An unknown tool
  (no hint) whose name only looks things up (`lookup`, `search`, `get`, ...) is a read, so it
  cannot satisfy a write step. A file target matches only the same normalized path: `..` is
  refused, and `/etc/out/a.txt` or `evil/out/a.txt` is not `out/a.txt`. Steps that drop,
  truncate, wipe, restore, reset, kill, purge or revert something are write steps, never thinking
  steps that tick with no call.

### Fixed

- macOS: `planloopd` no longer changes the process-wide umask to create its 0600 socket, which
  could race files other threads were creating (it broke the e2e tests on macOS). It binds inside
  a private 0700 directory `.bXXXX` and links the socket into place with `hard_link` instead of
  `rename`, so a socket another daemon created meanwhile is never replaced. If the temporary
  path would exceed the Unix socket path limit, binding fails with a clear error; nothing is bound
  outside the private directory, and cleanup only removes what the bind itself created. Leftover
  `.bXXXX` (and 0.1.0 `.bXXXXXXXX`) directories from a crash mid-bind are removed on the next
  bind only when the name matches that format exactly and the socket inside refuses connections.
  Linux keeps the thread-local umask.
- A run's success comes from the steps the engine proved itself, never from the plan file's
  checkboxes. A step line that a tool deleted or ticked `- [x]` still counts as open, and the run
  ends `error` with reason `unproven_steps`.
- A failed or stopped `exeat.run` (exit code not 0, stopped, or no exit code) is a failed call:
  it is not evidence, does not tick a step and is not reported to the model as a success. Tool
  success is now the tool's structured result, not a prefix of its text.
- The "step already has its write" check runs only when a redirect would move a step. It no longer
  clears the last-call-failed flag after every successful call.
- Crashes on untrusted input: a result like `İİİ moved to /é` panicked the redirect parser
  (it sliced the text with offsets from its lowercased copy); an RFC 3339 timestamp with a
  multibyte offset panicked `parse_rfc3339_nanos` (which now also checks field ranges); a streamed
  tool-call index of 4 billion allocated without bound (capped at 64 calls); a chunk size of
  `ffffffffffffffff` overflowed `dechunk`; a hand-edited step id `s4294967295` overflowed
  `next_step_id`.

### Security

- `rusqlite` 0.41 bundles SQLite 3.54, which fixes RUSTSEC-2026-0459 (uninitialized page-cache
  memory with a mismatched `-wal` file).
- The invented test key in the `secrets.rs` unit test is split so it no longer matches gitleaks.
  `contract/fixtures/secrets/cases.json` is unchanged (shared with Musterbook).

[Unreleased]: https://github.com/shipyard-media/planloop/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/shipyard-media/planloop/releases/tag/v0.1.0
