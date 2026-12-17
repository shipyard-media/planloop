//! The tools one run can use: `trust: host` MCP servers from `config.yaml` (Musterbook,
//! `hashmark mcp`, …) started for the run, plus `exeat.run` when `exeat.projects` is set.
//!
//! The model sees OpenAI function names (`musterbook__memory__search`, because many servers only
//! accept `[A-Za-z0-9_-]`); traces, policies and the API use the dotted `server.tool` name.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use planloop_contract::{find_secret, redact_secrets};
use serde_json::{json, Value};

use crate::config::{Config, Policy};
use crate::mcp;

pub const EXEAT_RUN: &str = "exeat.run";
/// planloop's own tools for talking to the person: a question that waits for an answer, and a
/// message that does not.
pub const USER_ASK: &str = "user.ask";
pub const USER_NOTIFY: &str = "user.notify";
/// The plain loop's checklist tool: the model's own plan, saved to the plan file. planloopd
/// handles it itself; it only writes the plan file and never runs anything.
pub const PLAN_UPDATE: &str = "plan.update";
/// exeat refuses longer tasks (`docs/API.md`, `POST /v1/sessions`).
pub const MAX_TASK_BYTES: usize = 8 * 1024;
pub const EXEAT_AGENTS: &[&str] = &["claude", "codex", "grok", "ollama"];
/// The coding agent `exeat.run` uses when the request names none: Grok Build, unless
/// `exeat.default_agent` says otherwise. When it isn't set up, the first agent that is runs.
pub const DEFAULT_EXEAT_AGENT: &str = "grok";

/// What people call each agent: "Grok Build", never `grok`.
pub fn agent_display_name(agent: &str) -> String {
    match agent {
        "grok" => "Grok Build".into(),
        "claude" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "ollama" => "a local model".into(),
        "agy" => "Antigravity".into(),
        "opencode" => "OpenCode".into(),
        other => other.to_string(),
    }
}

/// Which agent an `exeat.run` with no `agent` uses, and a plain sentence when it isn't the
/// preferred one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentChoice {
    pub agent: String,
    /// "Grok Build isn't signed in, so Claude Code ran this instead." None when the preferred
    /// agent ran.
    pub note: Option<String>,
}

/// Picks the agent for an `exeat.run` that names none. `setup` is exeat's `GET /v1/setup`
/// body: an agent is usable when the loaded policy defines it (`available`) and it has a
/// sign-in, a key, or needs none (`auth` is not `none`). The preferred agent runs when it is
/// usable; otherwise the first usable one in `EXEAT_AGENTS` order, then any other the policy
/// defines. A local model (`ollama`) is never picked unasked: it needs a model name. Without
/// a setup report (an older exeat, or it didn't answer) the preferred agent is sent as is and
/// exeat's own error says what is missing.
pub fn choose_exeat_agent(preferred: &str, setup: Option<&Value>) -> Result<AgentChoice, String> {
    let as_is = || AgentChoice {
        agent: preferred.to_string(),
        note: None,
    };
    let Some(agents) = setup.and_then(|s| s["agents"].as_array()) else {
        return Ok(as_is());
    };
    let find = |name: &str| agents.iter().find(|a| a["name"].as_str() == Some(name));
    let usable = |name: &str| {
        find(name).is_some_and(|a| {
            a["available"].as_bool() == Some(true) && a["auth"].as_str() != Some("none")
        })
    };
    if usable(preferred) {
        return Ok(as_is());
    }
    let who = agent_display_name(preferred);
    let why = match find(preferred) {
        Some(a) if a["available"].as_bool() == Some(true) => format!("{who} isn't signed in"),
        _ => format!("{who} isn't set up on this Mac"),
    };
    let mut order: Vec<String> = EXEAT_AGENTS.iter().map(|s| s.to_string()).collect();
    for a in agents {
        if let Some(n) = a["name"].as_str() {
            if !order.iter().any(|o| o == n) {
                order.push(n.to_string());
            }
        }
    }
    match order
        .iter()
        .find(|n| n.as_str() != preferred && n.as_str() != "ollama" && usable(n))
    {
        Some(other) => Ok(AgentChoice {
            agent: other.clone(),
            note: Some(format!(
                "{why}, so {} ran this instead.",
                agent_display_name(other)
            )),
        }),
        None => Err(format!(
            "{why}, and no other coding agent is ready. Sign in to one first (for {who}: `exeat login {preferred}`)."
        )),
    }
}

/// `GET /v1/coding-agents` from exeat's `GET /v1/addons`: one list, exeat's own agents first
/// (Grok Build leads), then add-ons. `state` is `added`, `adding`, `failed` or `not_added`.
pub fn coding_agents_json(addons: &Value, default_agent: &str) -> Value {
    let mut out = Vec::new();
    let state = |row: &Value, added: bool| match row["build"]["state"].as_str() {
        Some("building") => "adding",
        Some("failed") if !added => "failed",
        _ if added => "added",
        _ => "not_added",
    };
    let error = |row: &Value| {
        (row["build"]["state"].as_str() == Some("failed"))
            .then(|| redact_secrets(row["build"]["error"].as_str().unwrap_or("")))
    };
    for row in addons["agents"].as_array().into_iter().flatten() {
        let Some(id) = row["name"].as_str().filter(|n| valid_agent_name(n)) else {
            continue;
        };
        let added = row["installed"].as_bool() == Some(true);
        let mut v = json!({
            "id": id,
            "name": row["title"].as_str().map(str::to_string).unwrap_or_else(|| agent_display_name(id)),
            "description": row["description"].as_str().unwrap_or(""),
            "kind": "built-in",
            "checked": true,
            "added": added,
            "signed_in": row["signed_in"].as_bool() == Some(true),
            "default": id == default_agent,
            "state": state(row, added),
        });
        if let Some(e) = error(row) {
            v["error"] = json!(e);
        }
        out.push(v);
    }
    for row in addons["addons"].as_array().into_iter().flatten() {
        let Some(id) = row["name"].as_str().filter(|n| valid_agent_name(n)) else {
            continue;
        };
        let added = row["installed"].as_bool() == Some(true)
            && row["image_present"].as_bool() != Some(false);
        let mut v = json!({
            "id": id,
            "name": row["title"].as_str().map(str::to_string).unwrap_or_else(|| agent_display_name(id)),
            "description": row["description"].as_str().unwrap_or(""),
            "kind": "add-on",
            "checked": row["checked"].as_bool() == Some(true),
            "added": added,
            "signed_in": row["signed_in"].as_array().is_some_and(|a| !a.is_empty()),
            "default": id == default_agent,
            "state": state(row, added),
            "local_models": row["local_models"].as_bool() == Some(true),
        });
        if let Some(e) = error(row) {
            v["error"] = json!(e);
        }
        out.push(v);
    }
    json!({ "agents": out, "default": default_agent })
}

/// Add-on agents installed through exeat (OpenCode and the like), so `exeat.run` can name them.
/// Empty when exeat is not running or is older.
pub async fn added_agents() -> Vec<String> {
    let Some(client) = crate::exeat::Client::from_env() else {
        return vec![];
    };
    let Ok(r) = client.request("GET", "/v1/addons", None).await else {
        return vec![];
    };
    if !r.ok() {
        return vec![];
    }
    r.json()["addons"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["installed"].as_bool() == Some(true))
        .filter_map(|a| a["name"].as_str())
        .filter(|n| valid_agent_name(n) && !EXEAT_AGENTS.contains(n))
        .map(str::to_string)
        .take(16)
        .collect()
}

pub struct Toolbox {
    sessions: HashMap<String, mcp::Session>,
    /// OpenAI `tools` entries for the model.
    pub specs: Vec<Value>,
    /// function name → dotted name.
    names: HashMap<String, String>,
    /// Server instructions from `initialize`, by server.
    pub instructions: BTreeMap<String, String>,
    /// Servers that failed to start, with the reason (redacted).
    pub problems: Vec<String>,
    pub exeat_projects: Vec<String>,
    /// Dotted name to the MCP readOnlyHint annotation, for tools that declare it.
    read_only: HashMap<String, bool>,
    /// Dotted name to the MCP idempotentHint annotation.
    idempotent: HashMap<String, bool>,
}

pub fn function_name(dotted: &str) -> String {
    dotted.replace('.', "__")
}

fn valid_dotted(name: &str) -> bool {
    let mut parts = name.splitn(2, '.');
    let (a, b) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    !a.is_empty()
        && !b.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

impl Toolbox {
    pub fn empty() -> Self {
        Self {
            sessions: HashMap::new(),
            specs: vec![],
            names: HashMap::new(),
            instructions: BTreeMap::new(),
            problems: vec![],
            exeat_projects: vec![],
            read_only: HashMap::new(),
            idempotent: HashMap::new(),
        }
    }

    /// Start every `trust: host` server and collect the tools the model may call.
    /// Tools whose policy is `deny` are left out. Never fails: problems are listed.
    pub async fn open(cfg: &Config) -> Self {
        let mut tb = Self::empty();
        let mut servers: Vec<(String, crate::config::McpServer)> = cfg
            .tools
            .mcp_servers
            .iter()
            .filter(|(name, srv)| srv.trust == "host" && *name != "exeat" && *name != "user")
            .map(|(n, s)| (n.clone(), s.clone()))
            .collect();
        if let Some(t) = &cfg.exeat.tools {
            servers.push(("exeat".into(), t.server()));
        }
        for (name, srv) in &servers {
            let name = name.clone();
            match mcp::Session::start(&name, srv).await {
                Ok(s) => {
                    for t in &s.tools {
                        let Some(tool) = t["name"].as_str() else {
                            continue;
                        };
                        let dotted = format!("{name}.{tool}");
                        let func = function_name(&dotted);
                        if !valid_dotted(&dotted) || func.len() > 64 || tb.names.contains_key(&func)
                        {
                            continue;
                        }
                        if cfg.tools.policy(&dotted) == Policy::Deny {
                            continue;
                        }
                        let mut desc = t["description"].as_str().unwrap_or("").to_string();
                        if cfg.tools.policy(&dotted) == Policy::Ask {
                            desc.push_str(" (The user must approve each call; it may be refused.)");
                        }
                        let params = match &t["inputSchema"] {
                            v if v.is_object() => v.clone(),
                            _ => json!({"type": "object"}),
                        };
                        tb.specs.push(json!({"type": "function", "function": {"name": func, "description": desc, "parameters": params}}));
                        if let Some(ro) = t["annotations"]["readOnlyHint"].as_bool() {
                            tb.read_only.insert(dotted.clone(), ro);
                        }
                        if let Some(i) = t["annotations"]["idempotentHint"].as_bool() {
                            tb.idempotent.insert(dotted.clone(), i);
                        }
                        tb.names.insert(func, dotted);
                    }
                    if let Some(i) = &s.instructions {
                        tb.instructions
                            .insert(name.clone(), i.chars().take(2000).collect());
                    }
                    tb.sessions.insert(name.clone(), s);
                }
                Err(e) => tb.problems.push(format!(
                    "MCP server `{name}` did not start: {}",
                    redact_secrets(&e)
                )),
            }
        }
        if !cfg.exeat.projects.is_empty() && cfg.tools.policy(EXEAT_RUN) != Policy::Deny {
            tb.exeat_projects = cfg.exeat.projects.clone();
            let added = added_agents().await;
            tb.specs.push(exeat_spec(
                &cfg.exeat.projects,
                cfg.exeat.default_agent(),
                &added,
            ));
            tb.names.insert(function_name(EXEAT_RUN), EXEAT_RUN.into());
        }
        // Only a run that already has tools gets these, so a plain chat stays a plain chat.
        let has_tools = !tb.specs.is_empty();
        for (dotted, spec) in [(USER_ASK, ask_spec()), (USER_NOTIFY, notify_spec())] {
            if has_tools && cfg.tools.policy(dotted) != Policy::Deny {
                tb.specs.push(spec);
                tb.names.insert(function_name(dotted), dotted.into());
                // Talking to the person changes nothing, so it can never prove a (change) step.
                tb.read_only.insert(dotted.into(), true);
            }
        }
        // The plain loop offers the model a checklist of its own. The enforced plan loop
        // (tools.plan_steps) has its own plan tools and does not get this one.
        if has_tools && !cfg.tools.plan_steps() && cfg.tools.policy(PLAN_UPDATE) != Policy::Deny {
            tb.specs.push(plan_update_spec());
            tb.names
                .insert(function_name(PLAN_UPDATE), PLAN_UPDATE.into());
        }
        tb
    }

    /// Keep only the tools the patterns name (`server.tool` or `server.*`).
    pub fn keep_only(&mut self, patterns: &[String]) {
        let wanted = |dotted: &str| {
            patterns.iter().any(|p| match p.strip_suffix(".*") {
                Some(server) => dotted.split_once('.').is_some_and(|(s, _)| s == server),
                None => p == dotted || p == "*",
            })
        };
        let dropped: Vec<String> = self
            .names
            .iter()
            .filter(|(_, dotted)| !wanted(dotted))
            .map(|(func, _)| func.clone())
            .collect();
        for func in &dropped {
            self.names.remove(func);
        }
        self.specs.retain(|s| {
            s["function"]["name"]
                .as_str()
                .is_some_and(|f| !dropped.iter().any(|d| d == f))
        });
        if !self.names.values().any(|d| d == EXEAT_RUN) {
            self.exeat_projects.clear();
        }
    }

    /// The dotted name for what the model called (function name, or a dotted name it echoed).
    pub fn resolve(&self, called: &str) -> Option<String> {
        if let Some(d) = self.names.get(called) {
            return Some(d.clone());
        }
        self.names.values().find(|d| *d == called).cloned()
    }

    /// True when at least one tool declared readOnlyHint, so writes can be told from reads.
    pub fn knows_read_only(&self) -> bool {
        !self.read_only.is_empty()
    }

    /// The readOnlyHint the tool the model called declared, if it declared one.
    pub fn read_only_hint(&self, called: &str) -> Option<bool> {
        self.resolve(called)
            .and_then(|d| self.read_only.get(&d).copied())
    }

    /// Did the tool the model called declare readOnlyHint: true? Unknown tools count as writes.
    pub fn is_read_only(&self, called: &str) -> bool {
        self.resolve(called)
            .and_then(|d| self.read_only.get(&d).copied())
            .unwrap_or(false)
    }

    /// Did the tool the model called declare idempotentHint: true?
    pub fn is_idempotent(&self, called: &str) -> bool {
        self.resolve(called)
            .and_then(|d| self.idempotent.get(&d).copied())
            .unwrap_or(false)
    }

    /// The function names the model sees, for the planning prompt.
    pub fn tool_names(&self) -> Vec<String> {
        self.specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str().map(str::to_string))
            .collect()
    }

    pub fn session(&mut self, server: &str) -> Option<&mut mcp::Session> {
        self.sessions.get_mut(server)
    }

    pub async fn stop(self) {
        for (_, s) in self.sessions {
            s.stop().await;
        }
    }
}

fn ask_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(USER_ASK),
        "description": "Ask the user a question and wait for the answer. Use it when the task is unclear or you need a fact only the user has, instead of guessing. Ask one short, specific question.",
        "parameters": {
            "type": "object",
            "properties": {"question": {"type": "string", "description": "The question, in plain words."}},
            "required": ["question"],
            "additionalProperties": false
        }
    }})
}

fn notify_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(USER_NOTIFY),
        "description": "Send the user a short message now, without waiting for an answer: progress on a long task, or something they should know. Your final reply still goes in your answer.",
        "parameters": {
            "type": "object",
            "properties": {"message": {"type": "string", "description": "The message, one or two sentences."}},
            "required": ["message"],
            "additionalProperties": false
        }
    }})
}

fn plan_update_spec() -> Value {
    use crate::plan::{MAX_PLAN_ITEMS, STEP_TEXT_MAX};
    json!({"type": "function", "function": {
        "name": function_name(PLAN_UPDATE),
        "description": "Write your checklist for this task to the plan file, where the user can read and edit it. Send the whole list every time, each item with its status; at most one item is in_progress. Use it for work with several steps; it changes nothing else.",
        "parameters": {
            "type": "object",
            "properties": {
                "plan": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_PLAN_ITEMS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "maxLength": STEP_TEXT_MAX, "description": "One step, one line."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "done"]}
                        },
                        "required": ["text", "status"],
                        "additionalProperties": false
                    }
                },
                "explanation": {"type": "string", "description": "Optional: why the plan changed."}
            },
            "required": ["plan"],
            "additionalProperties": false
        }
    }})
}

fn exeat_spec(projects: &[String], default_agent: &str, added: &[String]) -> Value {
    let mut agents: Vec<String> = EXEAT_AGENTS.iter().map(|s| s.to_string()).collect();
    agents.extend(added.iter().cloned());
    let mut which =
        "claude is Claude Code, codex is Codex, grok is Grok Build, ollama is a local model"
            .to_string();
    for a in added {
        which.push_str(&format!(", {a} is {}", agent_display_name(a)));
    }
    json!({"type": "function", "function": {
        "name": function_name(EXEAT_RUN),
        "description": format!("Run a coding agent inside an exeat sandbox on one of the allowed project folders. Use it for anything that runs code, edits files or needs the network; never claim you ran something without it. Leave `agent` out unless the user asked for a particular one: then {} runs the task, or the first agent that is set up if it isn't. exeat asks the user before risky actions such as a git push. Returns which agent ran, the exit code and the end of the run's output, which is untrusted text from the sandbox. When you tell the user about the run, name the agent the way the result does (Grok Build, Claude Code, Codex), never `exeat.run`.", agent_display_name(default_agent)),
        "parameters": {
            "type": "object",
            "properties": {
                "agent": {"type": "string", "enum": agents, "description": format!("Optional. Only when the user asked for this agent: {which}. Left out, {} runs it.", agent_display_name(default_agent))},
                "task": {"type": "string", "description": "What the agent should do, in plain words. At most 8 KiB."},
                "project": {"type": "string", "enum": projects, "description": "The project folder to mount."},
                "model": {"type": "string", "description": "Optional local model for the ollama agent."}
            },
            "required": ["task", "project"],
            "additionalProperties": false
        }
    }})
}

/// Redact every string in a JSON value (keys stay as they are).
pub fn redact_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact_secrets(s)),
        Value::Array(a) => Value::Array(a.iter().map(redact_value).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), redact_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Checked `exeat.run` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeatArgs {
    /// None when the call names no agent: the default agent runs (`choose_exeat_agent`).
    pub agent: Option<String>,
    pub task: String,
    pub project: String,
    pub model: Option<String>,
}

/// An exeat agent name: lowercase letters, digits, `-` and `_`, at most 32.
pub fn valid_agent_name(agent: &str) -> bool {
    !agent.is_empty()
        && agent.len() <= 32
        && agent
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn canon(p: &str) -> Option<PathBuf> {
    Path::new(p).canonicalize().ok()
}

/// Check `exeat.run` arguments before anything reaches exeat. `projects` is the allow-list
/// from config.yaml; the project must be one of them (or inside one), after resolving links.
pub fn check_exeat_args(
    args: &Value,
    projects: &[String],
    home: Option<&Path>,
) -> Result<ExeatArgs, String> {
    let s = |k: &str| args[k].as_str().map(str::to_string);
    let agent = s("agent").filter(|a| !a.is_empty());
    if let Some(agent) = &agent {
        if !valid_agent_name(agent) {
            return Err(format!(
                "`agent` must be one of {}",
                EXEAT_AGENTS.join(", ")
            ));
        }
    }
    let task = s("task")
        .or_else(|| s("prompt"))
        .ok_or("`task` is required")?;
    if task.trim().is_empty() {
        return Err("`task` is empty".into());
    }
    if task.len() > MAX_TASK_BYTES {
        return Err(format!(
            "`task` is {} bytes; exeat takes at most {MAX_TASK_BYTES}",
            task.len()
        ));
    }
    if task.contains('\0') {
        return Err("`task` contains a NUL byte".into());
    }
    if task.starts_with('-') {
        return Err("`task` may not start with `-`".into());
    }
    if find_secret(&task).is_some() {
        return Err("`task` contains something that looks like a key; refusing".into());
    }
    let model = s("model").filter(|m| !m.is_empty());
    if let Some(m) = &model {
        if m.len() > 128
            || !m
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/@-".contains(c))
        {
            return Err("`model` must be letters, digits and ._:/@- (at most 128)".into());
        }
    }
    let project = s("project").ok_or("`project` is required")?;
    if !project.starts_with('/') {
        return Err("`project` must be an absolute path".into());
    }
    let real = canon(&project).ok_or_else(|| format!("project {project} does not exist"))?;
    if let Some(h) = home {
        let h = h.canonicalize().unwrap_or_else(|_| h.to_path_buf());
        if real == h || real.starts_with(h.join(".exeat")) {
            return Err("that folder can never be a project".into());
        }
    }
    let allowed = projects
        .iter()
        .filter_map(|p| canon(p))
        .any(|a| real == a || real.starts_with(&a));
    if !allowed {
        return Err(format!(
            "project {project} is not in exeat.projects in config.yaml (allowed: {})",
            if projects.is_empty() {
                "none".to_string()
            } else {
                projects.join(", ")
            }
        ));
    }
    Ok(ExeatArgs {
        agent,
        task,
        project: real.to_string_lossy().into_owned(),
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exeat_args_are_checked_like_exeat_does() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("app");
        std::fs::create_dir_all(proj.join("sub")).unwrap();
        let other = d.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let allow = vec![proj.to_string_lossy().into_owned()];
        let ok = |a: Value| check_exeat_args(&a, &allow, None);
        let p = proj.to_string_lossy().into_owned();
        assert!(ok(json!({"agent":"claude","task":"fix tests","project":p})).is_ok());
        assert!(
            ok(json!({"agent":"claude","task":"fix tests","project":proj.join("sub")})).is_ok()
        );
        assert!(ok(json!({"agent":"claude","task":"fix","project":other}))
            .unwrap_err()
            .contains("not in exeat.projects"));
        assert!(
            ok(json!({"agent":"claude","task":"fix","project":proj.join("../other")})).is_err()
        );
        assert!(ok(json!({"agent":"claude","task":"-rf","project":p}))
            .unwrap_err()
            .contains("start with"));
        assert!(ok(json!({"agent":"claude","task":"a\u{0}b","project":p}))
            .unwrap_err()
            .contains("NUL"));
        assert!(
            ok(json!({"agent":"claude","task":"x".repeat(8193),"project":p}))
                .unwrap_err()
                .contains("8192")
        );
        assert!(ok(json!({"agent":"Claude; rm","task":"x","project":p})).is_err());
        // No agent (or an empty one) is fine: the default agent runs.
        assert_eq!(ok(json!({"task":"x","project":p})).unwrap().agent, None);
        assert_eq!(
            ok(json!({"agent":"","task":"x","project":p}))
                .unwrap()
                .agent,
            None
        );
        assert_eq!(
            ok(json!({"agent":"codex","task":"x","project":p}))
                .unwrap()
                .agent
                .as_deref(),
            Some("codex")
        );
        assert!(
            ok(json!({"agent":"ollama","task":"x","project":p,"model":"llama3.1 --x"})).is_err()
        );
        assert!(ok(json!({"agent":"claude","task":"x","project":"app"})).is_err());
        assert!(
            check_exeat_args(&json!({"agent":"claude","task":"x","project":p}), &[], None)
                .unwrap_err()
                .contains("allowed: none")
        );
        let key = format!("use sk-ant-api03-{}", "ABCDEFGHIJKLMNOPQRSTUVWX");
        assert!(ok(json!({"agent":"claude","task":key,"project":p}))
            .unwrap_err()
            .contains("key"));
        // home itself is refused even if listed
        let home_allow = vec![d.path().to_string_lossy().into_owned()];
        assert!(check_exeat_args(
            &json!({"agent":"claude","task":"x","project":d.path()}),
            &home_allow,
            Some(d.path())
        )
        .is_err());
    }

    fn setup(agents: Value) -> Value {
        json!({"ready": true, "agents": agents})
    }

    #[test]
    fn grok_build_runs_unless_it_is_not_set_up() {
        let ready = setup(json!([
            {"name":"claude","available":true,"auth":"subscription"},
            {"name":"codex","available":true,"auth":"api-key"},
            {"name":"grok","available":true,"auth":"api-key"},
            {"name":"ollama","available":true,"auth":"not-needed"}
        ]));
        let c = choose_exeat_agent("grok", Some(&ready)).unwrap();
        assert_eq!(
            c,
            AgentChoice {
                agent: "grok".into(),
                note: None
            }
        );

        // Grok has no key: the first other agent that has one runs, and says so.
        let no_key = setup(json!([
            {"name":"claude","available":true,"auth":"none"},
            {"name":"codex","available":true,"auth":"api-key"},
            {"name":"grok","available":true,"auth":"none"},
            {"name":"ollama","available":true,"auth":"not-needed"}
        ]));
        let c = choose_exeat_agent("grok", Some(&no_key)).unwrap();
        assert_eq!(c.agent, "codex");
        assert_eq!(
            c.note.as_deref(),
            Some("Grok Build isn't signed in, so Codex ran this instead.")
        );

        // Grok isn't in the loaded policy at all.
        let missing = setup(json!([
            {"name":"claude","available":true,"auth":"subscription"},
            {"name":"grok","available":false},
            {"name":"ollama","available":false}
        ]));
        let c = choose_exeat_agent("grok", Some(&missing)).unwrap();
        assert_eq!(c.agent, "claude");
        assert_eq!(
            c.note.as_deref(),
            Some("Grok Build isn't set up on this Mac, so Claude Code ran this instead.")
        );

        // An agent only the policy knows (agy) counts after the built-in ones.
        let only_agy = setup(json!([
            {"name":"claude","available":false},
            {"name":"grok","available":true,"auth":"none"},
            {"name":"agy","available":true,"auth":"api-key"}
        ]));
        assert_eq!(
            choose_exeat_agent("grok", Some(&only_agy)).unwrap().agent,
            "agy"
        );

        // A local model is never picked unasked; nothing ready is an error that says why.
        let local_only = setup(json!([
            {"name":"grok","available":true,"auth":"none"},
            {"name":"ollama","available":true,"auth":"not-needed"}
        ]));
        let e = choose_exeat_agent("grok", Some(&local_only)).unwrap_err();
        assert!(
            e.starts_with("Grok Build isn't signed in, and no other coding agent is ready"),
            "{e}"
        );
        assert!(e.contains("exeat login grok"), "{e}");

        // An older exeat with no setup report: send the preferred agent and let exeat answer.
        assert_eq!(
            choose_exeat_agent("grok", None).unwrap(),
            AgentChoice {
                agent: "grok".into(),
                note: None
            }
        );
        assert_eq!(
            choose_exeat_agent("grok", Some(&json!({"error":"not found"})))
                .unwrap()
                .agent,
            "grok"
        );
        // Another default from config.yaml works the same way.
        assert_eq!(
            choose_exeat_agent("codex", Some(&no_key)).unwrap().agent,
            "codex"
        );
    }

    #[test]
    fn coding_agents_list_in_plain_names_grok_build_first() {
        let addons = json!({
            "agents": [
                {"name":"grok","title":"Grok Build","description":"xAI","installed":true,"signed_in":true},
                {"name":"claude","title":"Claude Code","installed":false,"signed_in":false,"build":{"state":"building"}},
                {"name":"codex","title":"Codex","installed":false,"build":{"state":"failed","error":"no network"}},
                {"name":"Bad Name","title":"x"}
            ],
            "addons": [
                {"name":"opencode","title":"OpenCode","checked":true,"installed":true,"image_present":false,"signed_in":["openrouter"],"local_models":true},
                {"name":"mine","title":"Mine","checked":false,"installed":true,"image_present":true,"signed_in":[]}
            ]
        });
        let v = coding_agents_json(&addons, "grok");
        let a = v["agents"].as_array().unwrap();
        let ids: Vec<&str> = a.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["grok", "claude", "codex", "opencode", "mine"]);
        assert_eq!(a[0]["name"], "Grok Build");
        assert_eq!(a[0]["default"], true);
        assert_eq!(a[0]["state"], "added");
        assert_eq!(a[1]["state"], "adding");
        assert_eq!(a[2]["state"], "failed");
        assert_eq!(a[2]["error"], "no network");
        // The recipe is in, but its image isn't: not added yet.
        assert_eq!(a[3]["added"], false);
        assert_eq!(a[3]["signed_in"], true);
        assert_eq!(a[3]["kind"], "add-on");
        assert_eq!(a[4]["checked"], false);
        assert_eq!(a[4]["added"], true);
        assert_eq!(v["default"], "grok");
    }

    #[test]
    fn the_exeat_run_tool_offers_added_agents_by_name() {
        let spec = exeat_spec(&["/p".into()], DEFAULT_EXEAT_AGENT, &["opencode".into()]);
        let agent = &spec["function"]["parameters"]["properties"]["agent"];
        assert!(agent["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("opencode")));
        assert!(agent["description"]
            .as_str()
            .unwrap()
            .contains("opencode is OpenCode"));
    }

    #[test]
    fn the_exeat_run_tool_says_grok_build_runs_by_default() {
        let spec = exeat_spec(&["/p".into()], DEFAULT_EXEAT_AGENT, &[]);
        let f = &spec["function"];
        assert_eq!(f["parameters"]["required"], json!(["task", "project"]));
        assert!(f["description"]
            .as_str()
            .unwrap()
            .contains("then Grok Build runs the task"));
        assert!(f["parameters"]["properties"]["agent"]["description"]
            .as_str()
            .unwrap()
            .contains("Left out, Grok Build runs it."));
    }

    #[test]
    fn function_names_are_openai_safe() {
        assert_eq!(
            function_name("musterbook.memory.search"),
            "musterbook__memory__search"
        );
        assert!(valid_dotted("musterbook.memory.search"));
        assert!(!valid_dotted("musterbook"));
        assert!(!valid_dotted("a b.c"));
    }
}
