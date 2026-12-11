//! `config.yaml`: model aliases (Tide-minimal) and MCP servers. Re-read on every message, so edits apply
//! without a restart. Never holds key values; the contract schema rejects them.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub models: Models,
    #[serde(default)]
    pub tools: Tools,
    /// M3: risky work through exeat. Absent or empty `projects` means no `exeat.run` tool.
    #[serde(default)]
    pub exeat: Exeat,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Exeat {
    /// Absolute project folders the model may hand to `exeat.run`. Empty by default.
    #[serde(default)]
    pub projects: Vec<String>,
    /// Wall-clock cap for one exeat run, in minutes (default 60). skipperd stops it after that.
    #[serde(default)]
    pub max_minutes: Option<u64>,
}

pub const DEFAULT_MAX_STEPS: u32 = 25;
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;

/// What happens when the model calls a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Allow,
    /// A pending approval that a person resolves (`skipper approve|deny tc_…`); refused on timeout.
    Ask,
    Deny,
}

/// Tools that always need a person, whatever config.yaml says (config can only tighten these).
pub fn builtin_ask(tool: &str) -> bool {
    let t = tool.split_once('.').map(|(_, t)| t).unwrap_or(tool);
    matches!(t, "memory.write" | "memory.append" | "export_html" | "export_pdf" | "open_in_hashmark")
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
    /// MCP servers by name. The name is the server part of `server.tool` (for example
    /// `almanac` in `almanac.memory.search`). This is the only way skipperd finds Almanac.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// `server.tool`, `server.*` or `*` to `allow | ask | deny`. The most specific key wins.
    #[serde(default)]
    pub approvals: BTreeMap<String, String>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    #[serde(default)]
    pub approval_timeout_secs: Option<u64>,
}

impl Tools {
    /// Policy for a dotted tool name. Built-in asks (memory writes, Hashmark exports and
    /// `open_in_hashmark`) can be tightened to `deny` but never loosened to `allow`.
    pub fn policy(&self, tool: &str) -> Policy {
        let server = tool.split('.').next().unwrap_or("");
        let configured = self
            .approvals
            .get(tool)
            .or_else(|| self.approvals.get(&format!("{server}.*")))
            .or_else(|| self.approvals.get("*"))
            .and_then(|s| parse_policy(s));
        match (builtin_ask(tool), configured) {
            (true, Some(Policy::Deny)) => Policy::Deny,
            (true, _) => Policy::Ask,
            (false, Some(p)) => p,
            (false, None) => Policy::Allow,
        }
    }
    pub fn max_steps(&self) -> u32 {
        self.max_steps.unwrap_or(DEFAULT_MAX_STEPS).clamp(1, 200)
    }
    pub fn approval_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.approval_timeout_secs.unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS).clamp(1, 86_400))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServer {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `host`: first-party, started by skipperd over stdio. `sandbox`: only through exeat (M3).
    pub trust: String,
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
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub secret: Option<String>,
}

/// One endpoint to try, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub alias: String,
    pub base_url: String,
    pub model: String,
}

impl Alias {
    /// Loopback http only. Anything else needs a key, which only exeat may hold.
    pub fn is_local(&self) -> bool {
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
            format!("no config.yaml at {}; run `skipper init` to write one", path.display())
        } else {
            format!("cannot read {}: {e}", path.display())
        }
    })?;
    let problems = skipper_contract::validate_config_yaml(&text);
    if !problems.is_empty() {
        return Err(format!("{} is invalid: {}", path.display(), problems.join("; ")));
    }
    serde_yaml_ng::from_str(&text).map_err(|e| format!("{} is invalid: {e}", path.display()))
}

impl Config {
    /// The alias to use (requested or default) followed by local fallbacks.
    pub fn resolve(&self, requested: Option<&str>) -> Result<Vec<Resolved>, String> {
        let name = requested.unwrap_or(&self.models.default);
        let primary = self.models.aliases.get(name).ok_or_else(|| {
            let known: Vec<_> = self.models.aliases.keys().cloned().collect();
            format!("unknown model alias `{name}`; config.yaml has: {}", known.join(", "))
        })?;
        if !primary.is_local() {
            return Err(frontier_error(name, primary));
        }
        let mut out = vec![Resolved {
            alias: name.to_string(),
            base_url: primary.base_url.clone(),
            model: primary.model.clone(),
        }];
        for fb in &self.models.fallback {
            if out.iter().any(|r| &r.alias == fb) {
                continue;
            }
            if let Some(a) = self.models.aliases.get(fb).filter(|a| a.is_local()) {
                out.push(Resolved { alias: fb.clone(), base_url: a.base_url.clone(), model: a.model.clone() });
            }
        }
        Ok(out)
    }
}

pub fn frontier_error(name: &str, a: &Alias) -> String {
    format!(
        "model alias `{name}` points at {} and needs a key. Frontier models are blocked until exeat ships egress for host clients (exeat ask E1); Skipper never holds keys. Use a local alias (Ollama, mlx_lm.server or LM Studio on 127.0.0.1).",
        a.base_url
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alias(u: &str) -> Alias {
        Alias { base_url: u.into(), model: "m".into(), secret: None }
    }

    #[test]
    fn approval_policy_only_tightens_builtins() {
        let mut t = Tools::default();
        assert_eq!(t.policy("almanac.memory.search"), Policy::Allow);
        assert_eq!(t.policy("almanac.memory.write"), Policy::Ask);
        assert_eq!(t.policy("almanac.memory.append"), Policy::Ask);
        assert_eq!(t.policy("hashmark.export_pdf"), Policy::Ask);
        t.approvals.insert("almanac.memory.write".into(), "allow".into());
        t.approvals.insert("almanac.memory.append".into(), "deny".into());
        t.approvals.insert("hashmark.*".into(), "ask".into());
        t.approvals.insert("exeat.run".into(), "ask".into());
        assert_eq!(t.policy("almanac.memory.write"), Policy::Ask);
        assert_eq!(t.policy("almanac.memory.append"), Policy::Deny);
        assert_eq!(t.policy("hashmark.outline"), Policy::Ask);
        assert_eq!(t.policy("exeat.run"), Policy::Ask);
        t.approvals.insert("*".into(), "deny".into());
        assert_eq!(t.policy("almanac.memory.search"), Policy::Deny);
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
}
