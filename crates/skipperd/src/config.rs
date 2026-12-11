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
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Tools {
    /// MCP servers by name. The name is the server part of `server.tool` (for example
    /// `almanac` in `almanac.memory.search`). This is the only way skipperd finds Almanac.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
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
