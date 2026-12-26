//! `config.yaml`: model aliases (Tide-minimal) and MCP servers. Re-read on every message, so edits apply
//! without a restart. Never holds key values; the contract schema rejects them.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub models: Models,
    #[serde(default)]
    pub tools: Tools,
    /// M3: risky work through exeat. Absent or empty `projects` means no `exeat.run` tool.
    #[serde(default)]
    pub exeat: Exeat,
    /// The conversation list: whether the model names a conversation after its first reply.
    #[serde(default)]
    pub conversations: Conversations,
    /// Built-in multi-stage workflows (such as the coding workflow).
    #[serde(default)]
    pub workflows: Workflows,
}

pub const DEFAULT_MAX_REVISIONS: u32 = 2;
pub const DEFAULT_MAX_VERIFY_FIXES: u32 = 3;
pub const DEFAULT_VERIFY_TIMEOUT_MINUTES: u32 = 20;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Workflows {
    #[serde(default)]
    pub coding: CodingWorkflow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowEnabled {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossFamily {
    #[default]
    Prefer,
    Require,
    Off,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalatePolicy {
    #[default]
    ModelThenAsk,
    Ask,
    Stop,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannerCommands {
    /// Run some planner `## Verify` commands without asking, when the `exeat.exec` tool policy
    /// is `allow` (#115). Everywhere, that is commands that only read or check files
    /// (`test -s page.html`, `grep -q total page.html`, `node --check app.js`). In an isolated
    /// per-conversation workspace (`PLANLOOP_HOME/workspaces/<conv>`) it also includes
    /// sandbox-local commands that run project code, such as `node --test tests/x.test.js`,
    /// `node -e '...'`, `cargo test`, `pytest` or `npm test`, trusting the exeat container
    /// and egress policy as the boundary. Installs, network programs, paths outside the
    /// workspace and shell features that hide what runs always ask; in shared, legacy and
    /// attached projects running project code (`node --test`, `node -e`) asks too. Commands
    /// run without asking get a fixed system `PATH`. See `verify_check`.
    #[default]
    Auto,
    /// Ask before every planner command.
    Ask,
    /// Never run planner commands.
    Never,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkflowRoles {
    #[serde(default)]
    pub planner: Vec<String>,
    #[serde(default)]
    pub coder: Vec<String>,
    #[serde(default)]
    pub reviewer: Vec<String>,
    #[serde(default)]
    pub rereviewer: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VerifyConfig {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub timeout_minutes: Option<u32>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub planner_commands: PlannerCommands,
}

impl VerifyConfig {
    /// Wall-clock cap for verification commands, in minutes (default 20, clamped 1..=240).
    pub fn timeout_minutes(&self) -> u32 {
        self.timeout_minutes
            .unwrap_or(DEFAULT_VERIFY_TIMEOUT_MINUTES)
            .clamp(1, 240)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodingWorkflow {
    #[serde(default)]
    pub enabled: WorkflowEnabled,
    #[serde(default)]
    pub roles: WorkflowRoles,
    #[serde(default)]
    pub cross_family: CrossFamily,
    #[serde(default)]
    pub max_revisions: Option<u32>,
    #[serde(default)]
    pub max_verify_fixes: Option<u32>,
    #[serde(default)]
    pub escalate: EscalatePolicy,
    #[serde(default)]
    pub verify: VerifyConfig,
    /// Clearly standalone one-off file requests ("Make me a quick html file to split this
    /// check", "Build a single-page HTML calculator") run as one ordinary turn that may write
    /// in the conversation's workspace, instead of the full coding workflow
    /// (`crate::artifact`). Default true.
    #[serde(default)]
    pub single_turn_artifacts: Option<bool>,
}

impl CodingWorkflow {
    /// `single_turn_artifacts` (default true).
    pub fn single_turn_artifacts(&self) -> bool {
        self.single_turn_artifacts.unwrap_or(true)
    }

    /// Maximum review-driven revision rounds (default 2, clamped 1..=5).
    pub fn max_revisions(&self) -> u32 {
        self.max_revisions
            .unwrap_or(DEFAULT_MAX_REVISIONS)
            .clamp(1, 5)
    }

    /// Maximum verification-failure fix attempts (default 3, clamped 1..=5).
    pub fn max_verify_fixes(&self) -> u32 {
        self.max_verify_fixes
            .unwrap_or(DEFAULT_MAX_VERIFY_FIXES)
            .clamp(1, 5)
    }

    /// Wall-clock cap for verification commands, in minutes (default 20, clamped 1..=240).
    pub fn timeout_minutes(&self) -> u32 {
        self.verify.timeout_minutes()
    }
}

pub const DEFAULT_COMPACTION_ENABLED: bool = true;
pub const DEFAULT_COMPACTION_MAX_ACTIVE_CHARS: usize = 48_000;
pub const DEFAULT_COMPACTION_KEEP_RECENT_TURNS: usize = 8;
pub const DEFAULT_COMPACTION_SUMMARY_MAX_CHARS: usize = 4_000;

/// Automatic rolling context compaction settings under `conversations.compaction`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CompactionConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub max_active_chars: Option<usize>,
    #[serde(default)]
    pub keep_recent_turns: Option<usize>,
    #[serde(default)]
    pub summary_max_chars: Option<usize>,
    #[serde(default)]
    pub model: Option<String>,
}

impl CompactionConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(DEFAULT_COMPACTION_ENABLED)
    }

    pub fn max_active_chars(&self) -> usize {
        self.max_active_chars
            .unwrap_or(DEFAULT_COMPACTION_MAX_ACTIVE_CHARS)
            .clamp(200, 1_000_000)
    }

    pub fn keep_recent_turns(&self) -> usize {
        self.keep_recent_turns
            .unwrap_or(DEFAULT_COMPACTION_KEEP_RECENT_TURNS)
            .clamp(2, 200)
    }

    pub fn summary_max_chars(&self) -> usize {
        self.summary_max_chars
            .unwrap_or(DEFAULT_COMPACTION_SUMMARY_MAX_CHARS)
            .clamp(256, 32_000)
    }

    pub fn model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Conversations {
    /// After a conversation's first reply, ask the model that answered for a short name
    /// (2 to 5 words) in one small extra call. Default true. A name the person gives always
    /// wins and is never replaced.
    #[serde(default)]
    pub auto_title: Option<bool>,
    /// Before a message in a conversation's own folder starts, ask Apple's on-device model (or
    /// else the conversation's own API model) which route it takes ([`crate::routes`]).
    /// Unset, it follows `auto_title`: both are small calls the person never sees.
    #[serde(default)]
    pub route_decider: Option<bool>,
    /// Where a new conversation's files live. `isolated` (the default): a folder of its own,
    /// `PLANLOOP_HOME/workspaces/<conv>`, that starts empty. `shared`: the folder
    /// `exeat.tools.project` (else the first of `exeat.projects`) for every conversation, as
    /// before. A conversation may still be attached to a configured project either way.
    #[serde(default)]
    pub workspace: Option<WorkspaceMode>,
    /// Automatic rolling context compaction for long-lived conversations.
    #[serde(default)]
    pub compaction: CompactionConfig,
}

/// `conversations.workspace`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    #[default]
    Isolated,
    Shared,
}

impl Conversations {
    pub fn auto_title(&self) -> bool {
        self.auto_title.unwrap_or(true)
    }

    pub fn route_decider(&self) -> bool {
        self.route_decider.unwrap_or_else(|| self.auto_title())
    }

    pub fn workspace(&self) -> WorkspaceMode {
        self.workspace.unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Exeat {
    /// Absolute project folders the model may hand to `exeat.run`. Empty by default.
    #[serde(default)]
    pub projects: Vec<String>,
    /// Wall-clock cap for one exeat run, in minutes (default 60). planloopd stops it after that.
    #[serde(default)]
    pub max_minutes: Option<u64>,
    /// The coding agent `exeat.run` uses when the request names none (default `claude`,
    /// Claude Code). When it isn't set up in exeat, the first agent that is runs instead.
    #[serde(default)]
    pub default_agent: Option<String>,
    /// The usual agent tools (`exeat.read`, `exeat.write`, `exeat.edit`, `exeat.glob`,
    /// `exeat.grep`, `exeat.exec`, `exeat.web_fetch`), each call run in an exeat sandbox by
    /// `exeat mcp`. Absent means none of them.
    #[serde(default)]
    pub tools: Option<ExeatTools>,
}

impl Exeat {
    /// The folder the agent's files live in: the tools' project, else the first of
    /// `projects`. Kip's photos and files are copied here, and `user.send_file` sends from it.
    pub fn project_folder(&self) -> Option<String> {
        self.tools
            .as_ref()
            .map(|t| t.project.clone())
            .or_else(|| self.projects.first().cloned())
    }

    /// `default_agent` when it is a valid agent name, else Claude Code.
    pub fn default_agent(&self) -> &str {
        self.default_agent
            .as_deref()
            .filter(|a| crate::tools::valid_agent_name(a))
            .unwrap_or(crate::tools::DEFAULT_EXEAT_AGENT)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExeatTools {
    /// Absolute host folder the tools work in; it is `/work` in the sandbox.
    pub project: String,
    /// The exeat command (default `exeat` on PATH).
    #[serde(default)]
    pub command: Option<String>,
    /// exeat's policy profile for the sandbox (default `tools`).
    #[serde(default)]
    pub profile: Option<String>,
}

impl ExeatTools {
    /// `exeat mcp`, started by planloopd like a `trust: host` server named `exeat`.
    pub fn server(&self) -> McpServer {
        let mut args = vec!["mcp".to_string(), "--project".into(), self.project.clone()];
        if let Some(p) = &self.profile {
            args.push("--profile".into());
            args.push(p.clone());
        }
        McpServer {
            command: self.command.clone().unwrap_or_else(|| "exeat".into()),
            args,
            trust: "host".into(),
            remote: None,
        }
    }
}

/// Tool sets every config has. `tools.toolsets` may add sets or replace one of these.
pub fn builtin_toolsets() -> BTreeMap<String, Vec<String>> {
    [
        (
            "files",
            &[
                "exeat.read",
                "exeat.write",
                "exeat.edit",
                "exeat.glob",
                "exeat.grep",
                "user.show",
                "preview.check",
            ][..],
        ),
        (
            "web",
            &[
                "web.search",
                "exeat.web_fetch",
                "exeat.web_screenshot",
                "exeat.browser_open",
                "exeat.browser_read",
                "exeat.browser_click",
                "exeat.browser_type",
                "exeat.browser_select",
                "exeat.browser_scroll",
                "exeat.browser_back",
                "exeat.browser_screenshot",
                "exeat.shop_search",
                "exeat.shop_cart",
                "user.show_cart",
            ][..],
        ),
        ("exec", &["exeat.exec", "exeat.install"][..]),
        ("delegate", &["exeat.run"][..]),
        ("memory", &["musterbook.*"][..]),
        ("ask", &["user.ask"][..]),
        ("notify", &["user.notify", "user.send_file"][..]),
        ("plan", &["plan.update"][..]),
        ("schedule", &["schedule.*"][..]),
        ("transcript", &["transcript.*", "photos.open"][..]),
        ("github", &["github.*"][..]),
        ("google", &["google.*"][..]),
        (
            "apple",
            &["contacts.*", "notes.*", "reminders.*", "messages.*"][..],
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
    .collect()
}

/// `tools.max_steps` values that were planloop's own default, and stood in the README's example
/// config to be copied. Nobody can tell a copied one from a chosen one, so they set no limit.
pub const OLD_DEFAULT_MAX_STEPS: [u32; 2] = [25, 100];
pub const DEFAULT_CARD_WAIT_SECS: u64 = 12 * 3600;
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 1800;

/// What happens when the model calls a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Allow,
    /// A pending approval that a person resolves (`planloop approve|deny tc_…`); refused on timeout.
    Ask,
    Deny,
}

/// Tools that always need a person, whatever config.yaml says (config can only tighten these):
/// memory and skill writes, Hashmark exports, and Google sends, trash and calendar changes.
pub fn builtin_ask(tool: &str) -> bool {
    let t = tool.split_once('.').map(|(_, t)| t).unwrap_or(tool);
    // Sending mail, trashing it and changing the calendar: every time.
    if tool.starts_with("google.") && crate::google::ASK_EVERY_TIME.contains(&t) {
        return true;
    }
    matches!(
        t,
        "memory.write"
            | "memory.append"
            | "memory.delete"
            | "skills.write"
            | "skills.delete"
            | "export_html"
            | "export_pdf"
            | "open_in_hashmark"
    )
}

fn parse_policy(s: &str) -> Option<Policy> {
    match s {
        "allow" => Some(Policy::Allow),
        "ask" => Some(Policy::Ask),
        "deny" => Some(Policy::Deny),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Tools {
    #[serde(default)]
    pub web_search: crate::web_search::Settings,
    /// MCP servers by name. The name is the server part of `server.tool` (for example
    /// `musterbook` in `musterbook.memory.search`). This is the only way planloopd finds Musterbook.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// `server.tool`, `server.*` or `*` to `allow | ask | deny`. The most specific key wins.
    #[serde(default)]
    pub approvals: BTreeMap<String, String>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    #[serde(default)]
    pub approval_timeout_secs: Option<u64>,
    /// How long a card in the app waits for the person, while nothing else runs.
    #[serde(default)]
    pub card_wait_secs: Option<u64>,
    /// The enforced plan loop: plan first, then work one checked step at a time (SPEC §5.2).
    /// Default false: the plain tool loop, where the model may keep its own checklist with
    /// `plan.update`. Only runs with tools use it.
    #[serde(default)]
    pub plan_steps: Option<bool>,
    /// Named sets of tools (`server.tool` or `server.*`), added to or replacing the built-in
    /// sets (files, web, exec, delegate, memory, ask, notify, plan, schedule, transcript).
    #[serde(default)]
    pub toolsets: BTreeMap<String, Vec<String>>,
    /// The sets a run gets when it names none. Empty: every tool.
    #[serde(default)]
    pub default_toolsets: Vec<String>,
}

impl Tools {
    /// Policy for a dotted tool name. Built-in asks (memory and skill writes, Hashmark exports,
    /// `open_in_hashmark`, changes to Apple Contacts, Notes and Reminders, and texts) can be tightened
    /// to `deny` but never loosened to `allow`.
    pub fn policy(&self, tool: &str) -> Policy {
        let server = tool.split('.').next().unwrap_or("");
        let remote = self.mcp_servers.get(server).is_some_and(|s| s.is_remote());
        self.policy_for(tool, remote)
    }

    /// [`Self::policy`], told whether the tool's server is a remote MCP server. A remote
    /// server's tools are `ask` unless `approvals` says otherwise: a third party wrote them,
    /// and they can act in the person's accounts.
    pub fn policy_for(&self, tool: &str, remote: bool) -> Policy {
        let server = tool.split('.').next().unwrap_or("");
        let named = self
            .approvals
            .get(tool)
            .or_else(|| self.approvals.get(&format!("{server}.*")))
            .and_then(|s| parse_policy(s));
        // A bare `*: allow` does not reach a remote server's tools: loosening those takes
        // their own `server.*` or `server.tool` key.
        let configured = named.or_else(|| {
            self.approvals
                .get("*")
                .and_then(|s| parse_policy(s))
                .filter(|p| !(remote && *p == Policy::Allow))
        });
        let always_asks =
            builtin_ask(tool) || crate::apple::always_asks(tool) || tool == crate::macs::MAC_RUN;
        match (always_asks, configured) {
            (true, Some(Policy::Deny)) => Policy::Deny,
            (true, _) => Policy::Ask,
            (false, Some(p)) => p,
            (false, None) if remote => Policy::Ask,
            (false, None) => Policy::Allow,
        }
    }
    /// The tool patterns of the named sets, or an error naming a set that does not exist.
    pub fn toolset_patterns(&self, names: &[String]) -> Result<Vec<String>, String> {
        let mut sets = builtin_toolsets();
        sets.extend(self.toolsets.clone());
        let mut out = Vec::new();
        for name in names {
            match sets.get(name.trim()) {
                Some(p) => out.extend(p.iter().cloned()),
                None => {
                    return Err(format!(
                        "there is no toolset `{name}`; the sets are {}",
                        sets.keys().cloned().collect::<Vec<_>>().join(", ")
                    ))
                }
            }
        }
        Ok(out)
    }
    pub fn plan_steps(&self) -> bool {
        self.plan_steps.unwrap_or(false)
    }
    /// The most model calls in one run, when the person set one themselves. Unset (the
    /// default), a run is limited by usage and by what the model can hold (`long_run`).
    pub fn max_steps(&self) -> Option<u32> {
        self.max_steps
            .filter(|n| !OLD_DEFAULT_MAX_STEPS.contains(n))
            .map(|n| n.max(1))
    }
    /// How long a card waits when the person asked for the work in the app: half a day, so one
    /// they didn't see in time is still there when they're back and the job goes on from it
    /// (planloop#182). `approval_timeout` stays for scheduled tasks and the command line, where
    /// nobody may be coming.
    pub fn card_wait(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.card_wait_secs
                .unwrap_or(DEFAULT_CARD_WAIT_SECS)
                .clamp(1, 86_400),
        )
    }
    pub fn approval_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.approval_timeout_secs
                .unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS)
                .clamp(1, 86_400),
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServer {
    /// The program to start, for a `host` server.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `host`: first-party, started by planloopd over stdio. `remote`: a remote MCP server
    /// (Streamable HTTP) that exeat keeps, with its address and token; planloopd reaches it
    /// through exeat and never holds the token. `sandbox`: only through exeat (M3).
    pub trust: String,
    /// For `trust: remote`, the server's name in exeat (`GET /v1/connections/mcp`).
    #[serde(default)]
    pub remote: Option<String>,
}

impl McpServer {
    /// A remote server exeat keeps under `name`.
    pub fn remote(name: &str) -> Self {
        Self {
            command: String::new(),
            args: vec![],
            trust: "remote".into(),
            remote: Some(name.to_string()),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.trust == "remote"
    }

    /// planloopd starts or connects to it for a run: `host` and `remote` servers.
    pub fn runs_in_planloopd(&self) -> bool {
        self.trust == "host" || self.is_remote()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Models {
    pub default: String,
    pub aliases: BTreeMap<String, Alias>,
    #[serde(default)]
    pub fallback: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Alias {
    /// Empty for `via: exeat` aliases.
    #[serde(default)]
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub secret: Option<String>,
    /// `exeat`: calls go over the exeat socket to its egress (E1), which holds the key.
    #[serde(default)]
    pub via: Option<String>,
    /// `anthropic | openai | xai | gemini | groq | openrouter`, with `via: exeat`.
    #[serde(default)]
    pub provider: Option<String>,
    /// Whether the model takes pictures as input. Absent: guessed from the provider and the
    /// model's name (`vision_guess`).
    #[serde(default)]
    pub vision: Option<bool>,
}

/// One endpoint to try, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub alias: String,
    pub base_url: String,
    pub model: String,
    /// `Some(provider)`: through exeat egress (`POST /v1/egress/{provider}/…` on the socket).
    pub egress: Option<String>,
    /// The model takes pictures as input (`Alias::sees_images`).
    pub vision: bool,
    /// `Some(agent)`: run the conversation turn through a signed-in coding agent CLI in exeat
    /// (`claude`, `codex`, `grok`, `agy`).
    pub subscription_agent: Option<String>,
    /// For a subscription agent picked as `agent/<cli>/<model_id>`: the model the CLI runs
    /// (`--model <model_id>` through exeat). `None` for a bare `agent/<cli>`, which runs the
    /// CLI's own default model.
    pub subscription_model: Option<String>,
}

/// Whether a model takes pictures, when config doesn't say. Claude models do; OpenAI's
/// GPT-4o, 4.1, 5 and o-series do; xAI's Grok 4 and vision models do; local models only when
/// their name says so (llava, `-vl`, `vision`, gemma3, llama4, …). Anything else: no, so a
/// text-only model never gets a request it would refuse.
pub fn vision_guess(provider: Option<&str>, model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| m.contains(w));
    match provider {
        Some("anthropic") => true,
        Some("openai") => {
            has(&["gpt-4o", "gpt-4.1", "gpt-4-turbo", "gpt-5", "chatgpt-4o"])
                || m.starts_with("o1")
                || m.starts_with("o3")
                || m.starts_with("o4")
        }
        Some("xai") => has(&["vision", "grok-4", "grok-5"]) && !has(&["code"]),
        Some("gemini") => has(&["gemini-2", "gemini-3", "flash", "pro", "vision"]),
        _ => has(&[
            "llava",
            "vision",
            "-vl",
            "vl:",
            "qwen2.5vl",
            "qwen3vl",
            "gemma3",
            "gemma-3",
            "gemma4",
            "llama4",
            "llama-4",
            "minicpm-v",
            "moondream",
            "pixtral",
            "mistral-small3.1",
            "mistral-small3.2",
        ]),
    }
}

/// Coding agent CLIs that can back main chat turns via a user's subscription in exeat.
pub const SUBSCRIPTION_AGENTS: &[&str] = &["claude", "codex", "grok", "agy"];

/// Parse a subscription coding-agent alias of the form `agent/{name}`.
pub fn parse_subscription_alias(alias: &str) -> Option<&str> {
    let agent = alias.strip_prefix("agent/")?;
    SUBSCRIPTION_AGENTS.contains(&agent).then_some(agent)
}

/// Parse a subscription alias: bare `agent/{cli}` (the CLI's default model) or the per-model
/// form `agent/{cli}/{model_id}` (e.g. `agent/claude/claude-opus-5-5`). Returns the CLI name
/// and, for the per-model form, the model id. The model id must be a plain CLI model id:
/// 1-128 characters of letters, digits, `.`, `_`, `-`, `:`, `+` or `/`, starting with a
/// letter or digit, so it can never be read as a CLI flag.
pub fn parse_subscription_model_alias(alias: &str) -> Option<(&str, Option<&str>)> {
    let rest = alias.strip_prefix("agent/")?;
    match rest.split_once('/') {
        None => SUBSCRIPTION_AGENTS.contains(&rest).then_some((rest, None)),
        Some((agent, model)) => {
            if !SUBSCRIPTION_AGENTS.contains(&agent) || !valid_subscription_model_id(model) {
                return None;
            }
            Some((agent, Some(model)))
        }
    }
}

/// Whether `model` is a plain CLI model id (see `parse_subscription_model_alias`).
pub fn valid_subscription_model_id(model: &str) -> bool {
    let mut bytes = model.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    model.len() <= 128
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'+' | b'/')
        })
}

/// The selectable alias for one model of a subscription CLI: `agent/{cli}/{model_id}`.
pub fn subscription_model_alias(agent: &str, model: &str) -> String {
    format!("agent/{agent}/{model}")
}

/// Human-readable source label for a subscription-backed coding agent, the same label used
/// as its `group` in `GET /v1/models`.
pub fn subscription_provider_label(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "grok" => "Grok Build",
        "agy" => "Antigravity",
        _ => "Subscription",
    }
}

/// Why a subscription agent can't be picked, in plain words, and the step that fixes it
/// (`sign_in` or `add`), for `GET /v1/models`. Never names the building blocks.
pub fn subscription_gap_words(
    agent: &str,
    gap: crate::exeat::SubscriptionGap,
) -> (String, &'static str) {
    let name = subscription_provider_label(agent);
    match gap {
        crate::exeat::SubscriptionGap::NotSignedIn => (
            format!("Sign in to {name} in Kip on your Mac to use it."),
            "sign_in",
        ),
        crate::exeat::SubscriptionGap::NotAdded => (
            format!(
                "{name} isn't added on your Mac yet. Set it up under Models in Kip's settings on the Mac."
            ),
            "add",
        ),
        crate::exeat::SubscriptionGap::Adding => (
            format!("{name} is still being added on your Mac. Try again when it's done."),
            "add",
        ),
    }
}

/// Why a message can't go to a subscription agent right now. Only a missing sign-in may read
/// as one: Kip answers `subscription_agent_error` with its Sign In card, and that card is a
/// dead end for an agent that is signed in but not ready (planloop#139). `gap` is `None` when
/// this Mac's agents didn't answer, so nothing is known.
pub fn subscription_refusal(agent: &str, gap: Option<crate::exeat::SubscriptionGap>) -> String {
    match gap {
        Some(crate::exeat::SubscriptionGap::NotSignedIn) => subscription_agent_error(agent),
        Some(gap) => subscription_gap_words(agent, gap).0,
        None => format!(
            "Kip couldn't check {} on your Mac just now. Try again in a moment.",
            subscription_provider_label(agent)
        ),
    }
}

/// Error returned when a subscription agent alias is requested but not signed in. Kip shows its
/// Sign In card for these words, so other reasons use `subscription_refusal`.
pub fn subscription_agent_error(agent: &str) -> String {
    format!(
        "subscription agent `agent/{agent}` is not signed in or available in exeat right now. Sign in on the Mac (`exeat login {agent}`) and make sure exeat's policy enables {agent}."
    )
}

/// Known exeat egress provider slugs. Any provider advertised in exeat's `egress.providers`
/// is also accepted dynamically; this list distinguishes inactive egress providers (409) from
/// typos or local alias names like `local/nope` (400 unknown model alias).
pub const KNOWN_EGRESS_PROVIDERS: &[&str] =
    &["anthropic", "openai", "xai", "gemini", "groq", "openrouter"];

pub fn is_known_egress_provider(provider: &str) -> bool {
    KNOWN_EGRESS_PROVIDERS.contains(&provider)
}

/// Parse an auto-discovered egress alias of the form `{provider}/{model_id}`.
/// Returns `Some((provider, model_id))` when `provider` is a valid non-reserved egress provider
/// slug (not `agent`, which is reserved for subscription coding agents) and `model_id` is a
/// non-empty single-line model identifier.
pub fn parse_discovered_alias(alias: &str) -> Option<(&str, &str)> {
    let (provider, model) = alias.split_once('/')?;
    if provider.is_empty()
        || provider == "agent"
        || !provider
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return None;
    }
    if model.is_empty() || model.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    Some((provider, model))
}

impl Alias {
    /// Synthetic alias for an auto-discovered exeat egress model.
    pub fn discovered(provider: &str, model: &str) -> Self {
        Self {
            base_url: String::new(),
            model: model.to_string(),
            secret: None,
            via: Some("exeat".to_string()),
            provider: Some(provider.to_string()),
            vision: None,
        }
    }

    /// Config's `vision`, else `vision_guess`.
    pub fn sees_images(&self) -> bool {
        self.vision
            .unwrap_or_else(|| vision_guess(self.provider.as_deref(), &self.model))
    }

    /// Loopback http only. Anything else needs a key, which only exeat may hold.
    pub fn egress_provider(&self) -> Option<&str> {
        if self.via.as_deref() == Some("exeat") {
            self.provider.as_deref()
        } else {
            None
        }
    }

    pub fn is_local(&self) -> bool {
        if self.via.is_some() {
            return false;
        }
        let rest = match self.base_url.strip_prefix("http://") {
            Some(r) => r,
            None => return false,
        };
        let host_port = rest.split('/').next().unwrap_or("");
        let host = if let Some(h) = host_port.strip_prefix('[') {
            h.split(']').next().unwrap_or("")
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        matches!(host, "127.0.0.1" | "localhost" | "::1")
    }
}

pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "no config.yaml at {}; run `planloop init` to write one",
                path.display()
            )
        } else {
            format!("cannot read {}: {e}", path.display())
        }
    })?;
    let problems = planloop_contract::validate_config_yaml(&text);
    if !problems.is_empty() {
        return Err(format!(
            "{} is invalid: {}",
            path.display(),
            problems.join("; ")
        ));
    }
    serde_yaml_ng::from_str(&text).map_err(|e| format!("{} is invalid: {e}", path.display()))
}

impl Config {
    /// The alias to use (requested or default) followed by its fallbacks. `egress` lists the
    /// providers exeat's health reports under `egress.providers` (with the `egress.v1`
    /// capability); a `via: exeat` alias is usable only when its provider is listed.
    pub fn resolve(
        &self,
        requested: Option<&str>,
        egress: &[String],
    ) -> Result<Vec<Resolved>, String> {
        self.resolve_with_agents(requested, egress, &[])
    }

    pub fn resolve_with_agents(
        &self,
        requested: Option<&str>,
        egress: &[String],
        subscription_agents: &[String],
    ) -> Result<Vec<Resolved>, String> {
        let name = requested.unwrap_or(&self.models.default);
        // An explicit config.yaml alias always wins over a subscription alias of the same name.
        if !self.models.aliases.contains_key(name) {
            if let Some((agent, model)) = parse_subscription_model_alias(name) {
                if !subscription_agents.iter().any(|a| a == agent) {
                    return Err(subscription_agent_error(agent));
                }
                return Ok(vec![Resolved {
                    alias: name.to_string(),
                    base_url: String::new(),
                    model: model.unwrap_or(agent).to_string(),
                    egress: None,
                    vision: false,
                    subscription_agent: Some(agent.to_string()),
                    subscription_model: model.map(str::to_string),
                }]);
            }
        }
        let synth: Option<Alias>;
        let primary: &Alias = if let Some(a) = self.models.aliases.get(name) {
            a
        } else if let Some((provider, model)) = parse_discovered_alias(name)
            .filter(|(p, _)| egress.iter().any(|e| e == p) || is_known_egress_provider(p))
        {
            if !crate::model::is_usable_chat_model(provider, model) {
                return Err(format!("model `{name}` is not a usable chat model"));
            }
            synth = Some(Alias::discovered(provider, model));
            synth.as_ref().unwrap()
        } else {
            let known: Vec<_> = self.models.aliases.keys().cloned().collect();
            return Err(format!(
                "unknown model alias `{name}`; config.yaml has: {}",
                known.join(", ")
            ));
        };
        let usable = |a: &Alias| match a.egress_provider() {
            Some(p) => egress.iter().any(|e| e == p),
            None => a.is_local(),
        };
        let resolved = |n: &str, a: &Alias| Resolved {
            alias: n.to_string(),
            base_url: a.base_url.clone(),
            model: a.model.clone(),
            egress: a.egress_provider().map(str::to_string),
            vision: a.sees_images(),
            subscription_agent: None,
            subscription_model: None,
        };
        if !usable(primary) {
            return Err(frontier_error(name, primary));
        }
        let mut out = vec![resolved(name, primary)];
        for fb in &self.models.fallback {
            if out.iter().any(|r| &r.alias == fb) {
                continue;
            }
            if let Some(a) = self.models.aliases.get(fb).filter(|a| usable(a)) {
                out.push(resolved(fb, a));
            }
        }
        Ok(out)
    }
}

pub fn frontier_error(name: &str, a: &Alias) -> String {
    if let Some(p) = a.egress_provider() {
        return format!(
            "model alias `{name}` needs exeat egress (E1) for {p}, and exeat does not offer it right now (its /v1/health has no `egress.v1` capability or does not list {p} under egress.providers, or exeat is not running). Planloop never holds keys. Use a local alias, or set up {p} in exeat."
        );
    }
    format!(
        "model alias `{name}` points at {} and needs a key. Planloop never holds keys: use `via: exeat` with a `provider` so exeat's egress (E1) adds it, or a local alias (Ollama, mlx_lm.server or LM Studio on 127.0.0.1).",
        a.base_url
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alias(u: &str) -> Alias {
        Alias {
            base_url: u.into(),
            model: "m".into(),
            secret: None,
            via: None,
            provider: None,
            vision: None,
        }
    }

    #[test]
    fn subscription_alias_parsing_and_resolution() {
        assert_eq!(parse_subscription_alias("agent/claude"), Some("claude"));
        assert_eq!(parse_subscription_alias("agent/codex"), Some("codex"));
        assert_eq!(parse_subscription_alias("agent/grok"), Some("grok"));
        assert_eq!(parse_subscription_alias("agent/agy"), Some("agy"));
        assert_eq!(parse_subscription_alias("agent/ollama"), None);
        assert_eq!(parse_subscription_alias("claude"), None);
        // The bare parser keeps its old meaning; the per-model form has its own parser.
        assert_eq!(
            parse_subscription_alias("agent/claude/claude-opus-5-5"),
            None
        );
        assert_eq!(
            parse_subscription_model_alias("agent/claude"),
            Some(("claude", None))
        );
        assert_eq!(
            parse_subscription_model_alias("agent/claude/claude-opus-5-5"),
            Some(("claude", Some("claude-opus-5-5")))
        );
        assert_eq!(
            parse_subscription_model_alias("agent/codex/gpt-6.2-astra"),
            Some(("codex", Some("gpt-6.2-astra")))
        );
        assert_eq!(
            parse_subscription_model_alias("agent/agy/gemini-4-neon-high"),
            Some(("agy", Some("gemini-4-neon-high")))
        );
        for bad in [
            "agent/claude/",
            "agent/claude/-x",
            "agent/claude/a b",
            "agent/ollama/x",
            "agent/claude/$(id)",
            "claude/opus",
        ] {
            assert_eq!(parse_subscription_model_alias(bad), None, "{bad}");
        }

        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/q\n  aliases:\n    local/q: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n",
        )
        .unwrap();
        let subs = vec!["claude".to_string()];
        let resolved = cfg
            .resolve_with_agents(Some("agent/claude"), &[], &subs)
            .unwrap();
        assert_eq!(resolved[0].alias, "agent/claude");
        assert_eq!(resolved[0].subscription_agent.as_deref(), Some("claude"));
        assert!(resolved[0].egress.is_none());

        // Explicit config.yaml alias named agent/claude takes precedence over subscription agent.
        let cfg_override: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/q\n  aliases:\n    local/q: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n    agent/claude: { base_url: \"http://127.0.0.1:11434/v1\", model: local-override }\n",
        )
        .unwrap();
        let ov = cfg_override
            .resolve_with_agents(Some("agent/claude"), &[], &subs)
            .unwrap();
        assert_eq!(ov[0].model, "local-override");
        assert!(ov[0].subscription_agent.is_none());

        let err = cfg
            .resolve_with_agents(Some("agent/codex"), &[], &subs)
            .unwrap_err();
        assert!(
            err.contains("agent/codex") && err.contains("exeat"),
            "{err}"
        );

        // Bare agent/claude runs the CLI default: no model is forwarded.
        assert_eq!(resolved[0].subscription_model, None);
        assert_eq!(resolved[0].model, "claude");

        // agent/claude/<model> runs that model.
        let per = cfg
            .resolve_with_agents(Some("agent/claude/claude-sonnet-5-5"), &[], &subs)
            .unwrap();
        assert_eq!(per[0].alias, "agent/claude/claude-sonnet-5-5");
        assert_eq!(per[0].subscription_agent.as_deref(), Some("claude"));
        assert_eq!(
            per[0].subscription_model.as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(per[0].model, "claude-sonnet-5-5");

        // Not signed in: refused, naming the bare agent.
        let err = cfg
            .resolve_with_agents(Some("agent/codex/gpt-6.2-astra"), &[], &subs)
            .unwrap_err();
        assert!(err.contains("agent/codex"), "{err}");

        // Explicit config.yaml alias named agent/claude/<model> takes precedence.
        let cfg_override: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/q\n  aliases:\n    local/q: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n    agent/claude/claude-sonnet-5-5: { base_url: \"http://127.0.0.1:11434/v1\", model: local-override }\n",
        )
        .unwrap();
        let ov = cfg_override
            .resolve_with_agents(Some("agent/claude/claude-sonnet-5-5"), &[], &subs)
            .unwrap();
        assert_eq!(ov[0].model, "local-override");
        assert!(ov[0].subscription_agent.is_none());
    }

    #[test]
    fn discovered_alias_parsing_and_resolution() {
        assert_eq!(
            parse_discovered_alias("anthropic/claude-sonnet-4-5"),
            Some(("anthropic", "claude-sonnet-4-5"))
        );
        assert_eq!(
            parse_discovered_alias("openrouter/anthropic/claude-sonnet-4.5"),
            Some(("openrouter", "anthropic/claude-sonnet-4.5"))
        );
        // Reserved for subscription coding agents.
        assert_eq!(parse_discovered_alias("agent/claude"), None);
        assert_eq!(parse_discovered_alias("no-slash"), None);
        assert_eq!(parse_discovered_alias("/missing-provider"), None);
        assert_eq!(parse_discovered_alias("openai/"), None);
        assert_eq!(parse_discovered_alias("OpenAI/gpt-5"), None);
        assert_eq!(parse_discovered_alias("openai/bad model"), None);

        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: local\n  aliases:\n    local: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n    frontier/claude: { via: exeat, provider: anthropic, model: claude-opus-4-5 }\n",
        )
        .unwrap();
        let egress = vec!["anthropic".to_string(), "xai".to_string()];

        // Config alias (even with a slash) still resolves first.
        let c = cfg.resolve(Some("frontier/claude"), &egress).unwrap();
        assert_eq!(c[0].alias, "frontier/claude");
        assert_eq!(c[0].model, "claude-opus-4-5");
        assert_eq!(c[0].egress.as_deref(), Some("anthropic"));

        // Auto-discovered model resolves directly when its provider is active in egress.
        let d = cfg.resolve(Some("xai/grok-4"), &egress).unwrap();
        assert_eq!(d[0].alias, "xai/grok-4");
        assert_eq!(d[0].model, "grok-4");
        assert_eq!(d[0].egress.as_deref(), Some("xai"));
        assert!(d[0].vision);

        // Non-chat discovered models are rejected at resolution time.
        let non_chat = cfg
            .resolve(
                Some("openai/text-embedding-3-large"),
                &["openai".to_string()],
            )
            .unwrap_err();
        assert!(non_chat.contains("not a usable chat model"), "{non_chat}");

        // Auto-discovered model for an inactive provider returns a clear frontier error.
        let err = cfg.resolve(Some("openai/gpt-5.2"), &egress).unwrap_err();
        assert!(
            err.contains("openai") && err.contains("exeat egress"),
            "{err}"
        );
    }

    #[test]
    fn vision_is_guessed_from_the_model_unless_config_says() {
        assert!(vision_guess(Some("anthropic"), "claude-sonnet-4-5"));
        assert!(vision_guess(Some("openai"), "gpt-4o-mini"));
        assert!(vision_guess(Some("openai"), "o4-mini"));
        assert!(!vision_guess(Some("openai"), "gpt-3.5-turbo"));
        assert!(vision_guess(Some("xai"), "grok-4"));
        assert!(!vision_guess(Some("xai"), "grok-code-fast-1"));
        assert!(vision_guess(None, "qwen2.5vl:7b"));
        assert!(vision_guess(None, "llava:13b"));
        assert!(vision_guess(None, "gemma3:12b"));
        assert!(!vision_guess(None, "qwen2.5-coder:7b"));
        assert!(!vision_guess(None, "llama3.1"));
        let mut a = alias("http://127.0.0.1:11434/v1");
        assert!(!a.sees_images());
        a.vision = Some(true);
        assert!(a.sees_images());
        a.model = "llava".into();
        a.vision = Some(false);
        assert!(!a.sees_images());
    }

    #[test]
    fn approval_policy_only_tightens_builtins() {
        let mut t = Tools::default();
        assert_eq!(t.policy("musterbook.memory.search"), Policy::Allow);
        assert_eq!(t.policy("musterbook.memory.write"), Policy::Ask);
        assert_eq!(t.policy("musterbook.memory.append"), Policy::Ask);
        assert_eq!(t.policy("musterbook.memory.delete"), Policy::Ask);
        assert_eq!(t.policy("musterbook.skills.write"), Policy::Ask);
        assert_eq!(t.policy("musterbook.skills.delete"), Policy::Ask);
        assert_eq!(t.policy("musterbook.skills.list"), Policy::Allow);
        assert_eq!(t.policy("musterbook.skills.read"), Policy::Allow);
        assert_eq!(t.policy("hashmark.export_pdf"), Policy::Ask);
        t.approvals
            .insert("musterbook.memory.write".into(), "allow".into());
        t.approvals
            .insert("musterbook.memory.append".into(), "deny".into());
        t.approvals.insert("hashmark.*".into(), "ask".into());
        t.approvals.insert("exeat.run".into(), "ask".into());
        assert_eq!(t.policy("musterbook.memory.write"), Policy::Ask);
        assert_eq!(t.policy("musterbook.memory.append"), Policy::Deny);
        assert_eq!(t.policy("hashmark.outline"), Policy::Ask);
        assert_eq!(t.policy("exeat.run"), Policy::Ask);
        t.approvals.insert("*".into(), "deny".into());
        assert_eq!(t.policy("musterbook.memory.search"), Policy::Deny);
    }

    #[test]
    fn exeat_aliases_need_the_provider_in_exeat_health() {
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: f/claude\n  aliases:\n    f/claude: { via: exeat, provider: anthropic, model: c }\n    f/gpt: { via: exeat, provider: openai, model: g }\n    local/coder: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n  fallback: [f/gpt, local/coder]\n",
        )
        .unwrap();
        let e = cfg.resolve(None, &[]).unwrap_err();
        assert!(e.contains("E1") && e.contains("anthropic"), "{e}");
        let chain = cfg.resolve(None, &["anthropic".into()]).unwrap();
        assert_eq!(
            chain.iter().map(|r| r.alias.as_str()).collect::<Vec<_>>(),
            ["f/claude", "local/coder"]
        );
        assert_eq!(chain[0].egress.as_deref(), Some("anthropic"));
        assert_eq!(chain[1].egress, None);
        let chain = cfg
            .resolve(Some("f/gpt"), &["openai".into(), "anthropic".into()])
            .unwrap();
        assert_eq!(chain.len(), 2);
    }

    #[test]
    fn toolsets_name_tools_and_config_sets_win() {
        let mut t = Tools::default();
        assert_eq!(
            t.toolset_patterns(&["web".into(), "ask".into()]).unwrap(),
            [
                "web.search",
                "exeat.web_fetch",
                "exeat.web_screenshot",
                "exeat.browser_open",
                "exeat.browser_read",
                "exeat.browser_click",
                "exeat.browser_type",
                "exeat.browser_select",
                "exeat.browser_scroll",
                "exeat.browser_back",
                "exeat.browser_screenshot",
                "exeat.shop_search",
                "exeat.shop_cart",
                "user.show_cart",
                "user.ask"
            ]
        );
        t.toolsets.insert(
            "web".into(),
            vec!["fetch.*".into(), "exeat.web_fetch".into()],
        );
        t.toolsets.insert("mail".into(), vec!["gmail.*".into()]);
        assert_eq!(
            t.toolset_patterns(&["web".into(), "mail".into()]).unwrap(),
            ["fetch.*", "exeat.web_fetch", "gmail.*"]
        );
        let e = t.toolset_patterns(&["nope".into()]).unwrap_err();
        assert!(
            e.contains("no toolset `nope`") && e.contains("files"),
            "{e}"
        );
    }

    #[test]
    fn remote_mcp_servers_are_checked_and_ask_by_default() {
        let base = "schema: 1\nmodels:\n  default: local/l\n  aliases:\n    local/l: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\ntools:\n  mcp_servers:\n";
        let ok = format!("{base}    shop: {{ trust: remote, remote: shop }}\n");
        let problems = planloop_contract::validate_config_yaml(&ok);
        assert!(problems.is_empty(), "{problems:?}");
        for bad in [
            "    shop: { trust: remote }\n",
            "    shop: { trust: remote, remote: shop, command: x }\n",
            "    shop: { trust: remote, remote: \"../x\" }\n",
            "    shop: { trust: host, remote: shop, command: x }\n",
            "    shop: { trust: host }\n",
        ] {
            let text = format!("{base}{bad}");
            assert!(
                !planloop_contract::validate_config_yaml(&text).is_empty(),
                "{bad}"
            );
        }
        let cfg: Config = serde_yaml_ng::from_str(&format!(
            "{ok}  approvals: {{ \"*\": allow, \"shop.search\": allow, \"other.*\": ask }}\n"
        ))
        .unwrap();
        let srv = &cfg.tools.mcp_servers["shop"];
        assert!(srv.is_remote() && srv.runs_in_planloopd());
        assert_eq!(cfg.tools.policy("shop.checkout"), Policy::Ask);
        assert_eq!(cfg.tools.policy("shop.search"), Policy::Allow);
        assert_eq!(cfg.tools.policy("musterbook.memory.search"), Policy::Allow);
        assert_eq!(cfg.tools.policy_for("found.tool", true), Policy::Ask);
        assert_eq!(cfg.tools.policy_for("found.tool", false), Policy::Allow);
    }

    #[test]
    fn exeat_tools_start_exeat_mcp_on_the_project() {
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: l\n  aliases:\n    l: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\nexeat:\n  tools: { project: /Users/me/app }\n",
        )
        .unwrap();
        let s = cfg.exeat.tools.unwrap().server();
        assert_eq!(s.command, "exeat");
        assert_eq!(s.args, ["mcp", "--project", "/Users/me/app"]);
        assert_eq!(s.trust, "host");
    }

    #[test]
    fn local_detection() {
        assert!(alias("http://127.0.0.1:11434/v1").is_local());
        assert!(alias("http://localhost:1234/v1").is_local());
        assert!(alias("http://[::1]:8080/v1").is_local());
        assert!(!alias("https://127.0.0.1:11434/v1").is_local());
        assert!(!alias("http://127.0.0.1.evil.com/v1").is_local());
        assert!(!alias("http://192.168.1.5:11434/v1").is_local());
        assert!(!alias("https://api.anthropic.com").is_local());
    }

    #[test]
    fn tool_step_and_approval_timeout_defaults_and_clamping() {
        let models = "models:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n";
        let parse = |extra: &str| -> Config {
            serde_yaml_ng::from_str(&format!("{models}{extra}")).unwrap()
        };
        let cfg = parse("");
        assert_eq!(DEFAULT_APPROVAL_TIMEOUT_SECS, 1800);
        assert_eq!(cfg.tools.max_steps(), None);
        assert_eq!(
            cfg.tools.approval_timeout(),
            std::time::Duration::from_secs(1800)
        );

        let set = parse("tools:\n  max_steps: 300\n  approval_timeout_secs: 7200\n");
        assert_eq!(set.tools.max_steps(), Some(300));
        assert_eq!(
            set.tools.approval_timeout(),
            std::time::Duration::from_secs(7200)
        );

        let high = parse("tools:\n  max_steps: 9999\n  approval_timeout_secs: 999999\n");
        assert_eq!(high.tools.max_steps(), Some(9999));
        assert_eq!(
            high.tools.approval_timeout(),
            std::time::Duration::from_secs(86_400)
        );

        let low = parse("tools:\n  max_steps: 0\n  approval_timeout_secs: 0\n");
        assert_eq!(low.tools.max_steps(), Some(1));
        // The old defaults, copied from the example config, limit nothing (kip#219).
        for old in [25, 100] {
            let cfg = parse(&format!("tools:\n  max_steps: {old}\n"));
            assert_eq!(cfg.tools.max_steps(), None);
        }
        assert_eq!(
            low.tools.approval_timeout(),
            std::time::Duration::from_secs(1)
        );
    }

    #[test]
    fn workflow_config_defaults_and_clamping() {
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n",
        )
        .unwrap();
        let w = &cfg.workflows.coding;
        assert_eq!(w.enabled, WorkflowEnabled::Auto);
        assert_eq!(w.cross_family, CrossFamily::Prefer);
        assert_eq!(w.escalate, EscalatePolicy::ModelThenAsk);
        // #115: read-only planner checks run without asking by default.
        assert_eq!(w.verify.planner_commands, PlannerCommands::Auto);
        assert_eq!(w.max_revisions(), 2);
        assert_eq!(w.max_verify_fixes(), 3);
        assert_eq!(w.timeout_minutes(), 20);
        assert_eq!(w.verify.timeout_minutes(), 20);

        let clamped: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\nworkflows:\n  coding:\n    enabled: always\n    cross_family: require\n    max_revisions: 99\n    max_verify_fixes: 0\n    escalate: stop\n    verify:\n      timeout_minutes: 999\n      planner_commands: never\n",
        )
        .unwrap();
        let cw = &clamped.workflows.coding;
        assert_eq!(cw.enabled, WorkflowEnabled::Always);
        assert_eq!(cw.cross_family, CrossFamily::Require);
        assert_eq!(cw.escalate, EscalatePolicy::Stop);
        assert_eq!(cw.verify.planner_commands, PlannerCommands::Never);
        for (text, want) in [
            ("auto", PlannerCommands::Auto),
            ("ask", PlannerCommands::Ask),
        ] {
            let c: Config = serde_yaml_ng::from_str(&format!(
                "models:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"http://127.0.0.1:11434/v1\", model: q }}\nworkflows:\n  coding:\n    verify:\n      planner_commands: {text}\n"
            ))
            .unwrap();
            assert_eq!(c.workflows.coding.verify.planner_commands, want, "{text}");
        }
        assert_eq!(cw.max_revisions(), 5);
        assert_eq!(cw.max_verify_fixes(), 1);
        assert_eq!(cw.timeout_minutes(), 240);
    }

    #[test]
    fn the_default_coding_agent_is_claude_code_unless_one_is_picked() {
        let cfg: Config = serde_yaml_ng::from_str("schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\n").unwrap();
        assert_eq!(cfg.exeat.default_agent(), "claude");
        let cfg: Config =
            serde_yaml_ng::from_str("schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\nexeat:\n  default_agent: codex\n").unwrap();
        assert_eq!(cfg.exeat.default_agent(), "codex");
        let cfg: Config =
            serde_yaml_ng::from_str("schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\nexeat:\n  default_agent: grok\n").unwrap();
        assert_eq!(cfg.exeat.default_agent(), "grok");
    }

    #[test]
    fn compaction_config_defaults_clamping_and_toolset() {
        let cfg: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\n",
        )
        .unwrap();
        let cc = &cfg.conversations.compaction;
        assert!(cc.enabled());
        assert_eq!(cc.max_active_chars(), DEFAULT_COMPACTION_MAX_ACTIVE_CHARS);
        assert_eq!(cc.keep_recent_turns(), DEFAULT_COMPACTION_KEEP_RECENT_TURNS);
        assert_eq!(cc.summary_max_chars(), DEFAULT_COMPACTION_SUMMARY_MAX_CHARS);
        assert_eq!(cc.model(), None);

        let clamped: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\nconversations:\n  compaction:\n    enabled: false\n    max_active_chars: 10\n    keep_recent_turns: 999\n    summary_max_chars: 50\n    model: \"  local/small  \"\n",
        )
        .unwrap();
        let c2 = &clamped.conversations.compaction;
        assert!(!c2.enabled());
        assert_eq!(c2.max_active_chars(), 200);
        assert_eq!(c2.keep_recent_turns(), 200);
        assert_eq!(c2.summary_max_chars(), 256);
        assert_eq!(c2.model(), Some("local/small"));

        let empty_model: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/x\n  aliases:\n    local/x: { base_url: \"http://127.0.0.1:1\", model: x }\nconversations:\n  compaction:\n    model: \"   \"\n",
        )
        .unwrap();
        assert_eq!(empty_model.conversations.compaction.model(), None);

        let patterns = cfg.tools.toolset_patterns(&["transcript".into()]).unwrap();
        assert_eq!(patterns, ["transcript.*", "photos.open"]);
    }
}
