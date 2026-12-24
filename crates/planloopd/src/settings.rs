//! Preferences set in the apps, kept apart from `config.yaml` (which a person edits by
//! hand, with comments planloopd would lose if it rewrote it):
//!
//! - `$PLANLOOP_HOME/settings.json`: `{"default_alias": "…"}`, the app-wide default model. It
//!   wins over `models.default` in `config.yaml` while that alias still exists there.
//! - `sessions/<conv>/model.json`: `{"alias": "…"}`, the model one conversation uses. It wins
//!   over the app-wide default while that alias still exists.
//!
//! - `settings.json` also keeps `{"default_agent": "…"}`, the coding agent `exeat.run` uses
//!   when a request names none. It wins over `exeat.default_agent` in `config.yaml`.
//!
//! - `{"web_search_provider": "…"}` is the web search service picked in Settings. It wins over
//!   `tools.web_search.provider` in `config.yaml`.
//!
//! - The optional owner display name lives alongside these choices in `settings.json`.
//!
//! Model choices are set through the API (`PUT /v1/models/default`, `PUT /v1/conversations/{id}/model`),
//! so a paired iPhone or iPad changes them as easily as the Mac. A message that names its own
//! `alias` still wins over both, for that message only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{Alias, Config, CrossFamily, EscalatePolicy, WorkflowEnabled};
use crate::paths::Paths;
use crate::util::atomic_write;

pub fn settings_path(paths: &Paths) -> PathBuf {
    paths.home.join("settings.json")
}

pub fn conv_model_path(paths: &Paths, conv: &str) -> PathBuf {
    paths.conv_dir(conv).join("model.json")
}

fn read_json(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

// Serialize read-modify-write operations so simultaneous edits preserve unrelated fields.
static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn write_field(path: &Path, key: &str, value: Option<&str>) -> Result<(), String> {
    let _guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v = read_json(path);
    match value {
        Some(a) => v[key] = json!(a),
        None => {
            v.as_object_mut().map(|o| o.remove(key));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    atomic_write(path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A field of `settings.json` as it is stored, or `null`.
pub(crate) fn read_value(paths: &Paths, key: &str) -> Value {
    read_json(&settings_path(paths))[key].clone()
}

/// [`read_value`] in another person's `settings.json`, for the owner's planloopd.
pub(crate) fn read_value_in(file: &Path, key: &str) -> Value {
    read_json(file)[key].clone()
}

/// Sets `key` in `settings.json` to any JSON value (`None` removes it), keeping every other field.
pub(crate) fn write_value(paths: &Paths, key: &str, value: Option<Value>) -> Result<(), String> {
    let path = settings_path(paths);
    let _guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v = read_json(&path);
    match value {
        Some(x) => v[key] = x,
        None => {
            v.as_object_mut().map(|o| o.remove(key));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    atomic_write(&path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn write_selection(
    path: &Path,
    alias_key: &str,
    source_key: &str,
    alias: Option<&str>,
    source: Option<&str>,
) -> Result<(), String> {
    let _guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v = read_json(path);
    match alias {
        Some(a) => {
            v[alias_key] = json!(a);
            match source {
                Some(s) => v[source_key] = json!(s),
                None => {
                    v.as_object_mut().map(|o| o.remove(source_key));
                }
            }
        }
        None => {
            if let Some(o) = v.as_object_mut() {
                o.remove(alias_key);
                o.remove(source_key);
            }
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    atomic_write(path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The app-wide default set in an app, as stored (it may name an alias config.yaml dropped).
pub fn stored_default(paths: &Paths) -> Option<String> {
    read_json(&settings_path(paths))["default_alias"]
        .as_str()
        .map(str::to_string)
}

pub fn stored_default_source(paths: &Paths) -> Option<String> {
    read_json(&settings_path(paths))["default_source"]
        .as_str()
        .map(str::to_string)
}

pub fn stored_display_name(paths: &Paths) -> Option<String> {
    read_json(&settings_path(paths))["display_name"]
        .as_str()
        .map(str::to_owned)
}

pub fn set_display_name(paths: &Paths, name: Option<&str>) -> Result<(), String> {
    write_field(&settings_path(paths), "display_name", name)
}

const WEB_SEARCH: &str = "web_search_provider";

/// The web search service in effect: the one picked in Settings, else config.yaml's. Everyone
/// in the family searches with the owner's, since the key is the owner's, so a member's space
/// reads the owner's `settings.json`. Read for each search, so a change counts at once.
pub fn web_search_provider(paths: &Paths, cfg: Option<&Config>) -> crate::web_search::Provider {
    let file = crate::spaces::owner_config()
        .map(|config| config.with_file_name("settings.json"))
        .unwrap_or_else(|| settings_path(paths));
    read_json(&file)[WEB_SEARCH]
        .as_str()
        .and_then(crate::web_search::Provider::from_id)
        .or_else(|| cfg.map(|c| c.tools.web_search.provider))
        .unwrap_or_default()
}

pub fn set_web_search_provider(
    paths: &Paths,
    provider: crate::web_search::Provider,
) -> Result<(), String> {
    write_field(&settings_path(paths), WEB_SEARCH, Some(provider.id()))
}

/// A conversation's own model, as stored.
pub fn stored_conv_alias(paths: &Paths, conv: &str) -> Option<String> {
    read_json(&conv_model_path(paths, conv))["alias"]
        .as_str()
        .map(str::to_string)
}

pub fn stored_conv_source(paths: &Paths, conv: &str) -> Option<String> {
    read_json(&conv_model_path(paths, conv))["source"]
        .as_str()
        .map(str::to_string)
}

pub fn set_default(paths: &Paths, alias: Option<&str>) -> Result<(), String> {
    write_selection(
        &settings_path(paths),
        "default_alias",
        "default_source",
        alias,
        None,
    )
}

pub fn set_default_with_source(
    paths: &Paths,
    alias: Option<&str>,
    source: Option<&str>,
) -> Result<(), String> {
    write_selection(
        &settings_path(paths),
        "default_alias",
        "default_source",
        alias,
        source,
    )
}

pub fn set_conv_alias(paths: &Paths, conv: &str, alias: Option<&str>) -> Result<(), String> {
    write_selection(
        &conv_model_path(paths, conv),
        "alias",
        "source",
        alias,
        None,
    )
}

pub fn set_conv_alias_with_source(
    paths: &Paths,
    conv: &str,
    alias: Option<&str>,
    source: Option<&str>,
) -> Result<(), String> {
    write_selection(
        &conv_model_path(paths, conv),
        "alias",
        "source",
        alias,
        source,
    )
}

/// The default coding agent set in an app, if it's a valid agent name.
pub fn stored_default_agent(paths: &Paths) -> Option<String> {
    read_json(&settings_path(paths))["default_agent"]
        .as_str()
        .filter(|a| crate::tools::valid_agent_name(a))
        .map(str::to_string)
}

pub fn set_default_agent(paths: &Paths, agent: Option<&str>) -> Result<(), String> {
    write_field(&settings_path(paths), "default_agent", agent)
}

/// Persisted app/API overrides for the built-in coding workflow, kept in `settings.json`
/// under `workflows.coding`. Precedence: settings override > `config.yaml` > built-in default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingWorkflowOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<WorkflowEnabled>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_family: Option<CrossFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_revisions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_verify_fixes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate: Option<EscalatePolicy>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, Vec<String>>,
}

impl CodingWorkflowOverrides {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.cross_family.is_none()
            && self.max_revisions.is_none()
            && self.max_verify_fixes.is_none()
            && self.escalate.is_none()
            && self.roles.is_empty()
    }
}

/// Read persisted coding workflow overrides from `settings.json`.
pub fn stored_coding_workflow(paths: &Paths) -> CodingWorkflowOverrides {
    let root = read_json(&settings_path(paths));
    let Some(v) = root.get("workflows").and_then(|w| w.get("coding")) else {
        return CodingWorkflowOverrides::default();
    };
    serde_json::from_value(v.clone()).unwrap_or_default()
}

/// Persist coding workflow overrides to `settings.json` atomically.
pub fn save_coding_workflow(
    paths: &Paths,
    overrides: &CodingWorkflowOverrides,
) -> Result<(), String> {
    let path = settings_path(paths);
    let mut root = read_json(&path);
    if overrides.is_empty() {
        if let Some(wf) = root.get_mut("workflows").and_then(Value::as_object_mut) {
            wf.remove("coding");
            if wf.is_empty() {
                if let Some(obj) = root.as_object_mut() {
                    obj.remove("workflows");
                }
            }
        }
    } else {
        let val = serde_json::to_value(overrides).map_err(|e| e.to_string())?;
        if !root.get("workflows").is_some_and(Value::is_object) {
            root["workflows"] = json!({});
        }
        root["workflows"]["coding"] = val;
    }
    let mut bytes = serde_json::to_vec_pretty(&root).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    atomic_write(&path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Merge coding workflow settings overrides on top of `Config` (settings > config > default).
pub fn apply_coding_workflow(cfg: &mut Config, overrides: &CodingWorkflowOverrides) {
    let wf = &mut cfg.workflows.coding;
    if let Some(enabled) = overrides.enabled {
        wf.enabled = enabled;
    }
    if let Some(cf) = overrides.cross_family {
        wf.cross_family = cf;
    }
    if let Some(mr) = overrides.max_revisions {
        wf.max_revisions = Some(mr);
    }
    if let Some(mv) = overrides.max_verify_fixes {
        wf.max_verify_fixes = Some(mv);
    }
    if let Some(esc) = overrides.escalate {
        wf.escalate = esc;
    }
    if let Some(list) = overrides.roles.get("planner").filter(|l| !l.is_empty()) {
        wf.roles.planner = list.clone();
    }
    if let Some(list) = overrides.roles.get("coder").filter(|l| !l.is_empty()) {
        wf.roles.coder = list.clone();
    }
    if let Some(list) = overrides.roles.get("reviewer").filter(|l| !l.is_empty()) {
        wf.roles.reviewer = list.clone();
    }
    if let Some(list) = overrides.roles.get("rereviewer").filter(|l| !l.is_empty()) {
        wf.roles.rereviewer = list.clone();
    }
}

/// `config.yaml` with the choices made in the apps applied: the default coding agent, the
/// coding workflow overrides, and the Apple connections that are on (`apple::apply`).
pub fn apply(paths: &Paths, mut cfg: Config) -> Config {
    if let Some(agent) = stored_default_agent(paths) {
        cfg.exeat.default_agent = Some(agent);
    }
    let wf_overrides = stored_coding_workflow(paths);
    apply_coding_workflow(&mut cfg, &wf_overrides);
    crate::apple::apply(
        &mut cfg,
        &crate::apple::stored(paths),
        crate::apple::helper_path().as_deref(),
    );
    cfg
}

fn selection_valid(
    cfg: &Config,
    egress: Option<&[String]>,
    alias: &str,
    source: Option<&str>,
) -> bool {
    if cfg.models.aliases.contains_key(alias) {
        return true;
    }
    // If the user explicitly selected a config.yaml alias and later removed it from config.yaml,
    // fall back to config.yaml's default rather than silently rerouting off-machine to an egress
    // provider whose prefix happens to match the removed alias name.
    // Only a choice an app recorded as auto-discovered is treated as discovered. A missing
    // source means a file written before sources were recorded, when every saved choice was a
    // config.yaml alias, so it counts as "config" too: once that alias is gone from
    // config.yaml the choice falls back instead of being read as "<provider>/<model>".
    if !matches!(source, Some("discovered") | Some("subscription")) {
        return false;
    }
    if crate::config::parse_subscription_model_alias(alias).is_some() {
        // One this person signed in to: `choosable` takes no other.
        return true;
    }
    if let Some((provider, model_id)) = crate::config::parse_discovered_alias(alias) {
        if !crate::model::is_usable_chat_model(provider, model_id) {
            return false;
        }
        return match egress {
            Some(active) => active.iter().any(|e| e == provider),
            None => crate::config::is_known_egress_provider(provider),
        };
    }
    false
}

/// The app-wide default in effect: the one set in an app while config.yaml still has it or it
/// names a valid auto-discovered egress model (`{provider}/{model}`), else config.yaml's
/// `models.default`.
pub fn effective_default(paths: &Paths, cfg: &Config) -> String {
    let source = stored_default_source(paths);
    stored_default(paths)
        .filter(|a| selection_valid(cfg, None, a, source.as_deref()))
        .unwrap_or_else(|| cfg.models.default.clone())
}

/// Like `effective_default`, but checks discovered selections against the live active egress
/// provider list.
pub fn effective_default_for_egress(paths: &Paths, cfg: &Config, egress: &[String]) -> String {
    let source = stored_default_source(paths);
    stored_default(paths)
        .filter(|a| selection_valid(cfg, Some(egress), a, source.as_deref()))
        .unwrap_or_else(|| cfg.models.default.clone())
}

/// The default stored in the `settings.json` at `file`, when a family member can use it: a
/// model behind a key that is saved now, or a local model. Never one from a plan, which is only
/// for the person who signed in to it (kip#202).
pub fn family_choice(file: &Path, cfg: &Config, egress: &[String]) -> Option<String> {
    let v = read_json(file);
    let alias = v["default_alias"].as_str()?;
    let usable = match cfg.models.aliases.get(alias) {
        Some(a) => match a.egress_provider() {
            Some(p) => egress.iter().any(|e| e == p),
            None => a.is_local(),
        },
        None => {
            crate::config::parse_subscription_model_alias(alias).is_none()
                && selection_valid(cfg, Some(egress), alias, v["default_source"].as_str())
        }
    };
    usable.then(|| alias.to_string())
}

/// The plan model someone picked in `file`, their `settings.json` (`agent/claude`, say). It
/// stands until they pick another or sign out: when the plan can't answer, Kip says so instead
/// of moving to a key someone pays for.
pub fn plan_choice(file: &Path) -> Option<String> {
    let v = read_json(file);
    let alias = v["default_alias"].as_str()?;
    (v["default_source"] == "subscription"
        && crate::config::parse_subscription_model_alias(alias).is_some())
    .then(|| alias.to_string())
}

/// A conversation's own model while config.yaml still has it or it names a valid auto-discovered
/// egress model. `None` means it follows the app-wide default.
pub fn conv_alias(paths: &Paths, cfg: &Config, conv: &str) -> Option<String> {
    let source = stored_conv_source(paths, conv);
    stored_conv_alias(paths, conv).filter(|a| selection_valid(cfg, None, a, source.as_deref()))
}

pub fn conv_alias_for_egress(
    paths: &Paths,
    cfg: &Config,
    conv: &str,
    egress: &[String],
) -> Option<String> {
    let source = stored_conv_source(paths, conv);
    stored_conv_alias(paths, conv)
        .filter(|a| selection_valid(cfg, Some(egress), a, source.as_deref()))
}

/// The alias a message uses: the one it names, else its conversation's, else the default.
pub fn alias_for(paths: &Paths, cfg: &Config, conv: &str, requested: Option<&str>) -> String {
    requested
        .map(str::to_string)
        .or_else(|| conv_alias(paths, cfg, conv))
        .unwrap_or_else(|| effective_default(paths, cfg))
}

pub fn alias_for_egress(
    paths: &Paths,
    cfg: &Config,
    conv: &str,
    requested: Option<&str>,
    egress: &[String],
) -> String {
    requested
        .map(str::to_string)
        .or_else(|| conv_alias_for_egress(paths, cfg, conv, egress))
        .unwrap_or_else(|| effective_default_for_egress(paths, cfg, egress))
}

/// The name a person knows a model by: "Claude Opus 4.5" for `claude-opus-4-5`, "GPT-5.1" for
/// `gpt-5.1`, "Grok 4" for `grok-4`. A local model keeps its own name (`qwen3:14b`), which is
/// how Ollama and LM Studio show it.
pub fn display_name(a: &Alias) -> String {
    let id = a.model.trim();
    let id = id.rsplit('/').next().unwrap_or(id);
    if a.egress_provider().is_none() || id.contains(':') {
        return id.to_string();
    }
    let mut words: Vec<String> = Vec::new();
    for part in id.split(['-', '_']).filter(|p| !p.is_empty()) {
        // A date stamp (`20250929`) or `latest` says nothing to a person.
        if (part.len() == 8 && part.chars().all(|c| c.is_ascii_digit())) || part == "latest" {
            continue;
        }
        let numeric = part.chars().all(|c| c.is_ascii_digit() || c == '.');
        if numeric {
            // `4-5` is version 4.5: join a number onto the number before it.
            if let Some(last) = words.last_mut() {
                if last.chars().all(|c| c.is_ascii_digit() || c == '.') && !last.contains('.') {
                    last.push('.');
                    last.push_str(part);
                    continue;
                }
            }
            words.push(part.to_string());
            continue;
        }
        let w = match part.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_string(),
            "o1" | "o3" | "o4" => part.to_string(),
            p => {
                let mut c = p.chars();
                match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    None => String::new(),
                }
            }
        };
        words.push(w);
    }
    if words.is_empty() {
        return id.to_string();
    }
    // GPT joins its version with a hyphen, as OpenAI writes it ("GPT-5.1").
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            if words[i - 1] == "GPT" {
                out.push('-');
            } else {
                out.push(' ');
            }
        }
        out.push_str(w);
    }
    out
}

/// Who serves a model, in plain words: "Anthropic", or "On This Mac" for a local model.
pub fn provider_label(a: &Alias) -> String {
    a.egress_provider()
        .map_or_else(|| "On This Mac".into(), service_name)
}

/// A model service by the name people know it by.
pub fn service_name(provider: &str) -> String {
    match provider {
        "anthropic" => "Anthropic".into(),
        "openai" => "OpenAI".into(),
        "xai" => "xAI".into(),
        "google" | "gemini" => "Gemini".into(),
        "groq" => "Groq".into(),
        "openrouter" => "OpenRouter".into(),
        p => {
            let mut c = p.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_round_trips_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        set_display_name(&paths, Some("Todd")).unwrap();
        set_default(&paths, Some("local/model")).unwrap();
        assert_eq!(stored_display_name(&paths).as_deref(), Some("Todd"));
        set_display_name(&paths, None).unwrap();
        assert_eq!(stored_display_name(&paths), None);
        assert_eq!(stored_default(&paths).as_deref(), Some("local/model"));
    }

    #[test]
    fn settings_without_display_name_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::write(settings_path(&paths), r#"{"default_alias":"local/model"}"#).unwrap();
        assert_eq!(stored_display_name(&paths), None);
        assert_eq!(stored_default(&paths).as_deref(), Some("local/model"));
    }

    fn alias(provider: Option<&str>, model: &str) -> Alias {
        Alias {
            base_url: if provider.is_some() {
                String::new()
            } else {
                "http://127.0.0.1:11434/v1".into()
            },
            model: model.into(),
            secret: None,
            via: provider.map(|_| "exeat".to_string()),
            provider: provider.map(str::to_string),
            vision: None,
        }
    }

    #[test]
    fn the_default_agent_set_in_an_app_wins_over_config() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: d.path().to_path_buf(),
            socket: d.path().join("s"),
            cache_dir: d.path().join("c"),
        };
        let mut cfg: Config =
            serde_yaml_ng::from_str("models:\n  default: a\n  aliases: {}\n").unwrap();
        cfg.exeat.default_agent = Some("claude".into());
        assert_eq!(apply(&paths, cfg.clone()).exeat.default_agent(), "claude");
        set_default_agent(&paths, Some("codex")).unwrap();
        assert_eq!(stored_default_agent(&paths).as_deref(), Some("codex"));
        assert_eq!(apply(&paths, cfg.clone()).exeat.default_agent(), "codex");
        // A name that isn't an agent is ignored, and null goes back to config.yaml's.
        write_field(&settings_path(&paths), "default_agent", Some("../x")).unwrap();
        assert_eq!(apply(&paths, cfg.clone()).exeat.default_agent(), "claude");
        set_default_agent(&paths, None).unwrap();
        assert_eq!(apply(&paths, cfg).exeat.default_agent(), "claude");
    }

    #[test]
    fn model_names_read_the_way_people_say_them() {
        let a = |m: &str| display_name(&alias(Some("anthropic"), m));
        assert_eq!(a("claude-opus-4-5"), "Claude Opus 4.5");
        assert_eq!(a("claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
        assert_eq!(a("claude-sonnet-4-5"), "Claude Sonnet 4.5");
        assert_eq!(a("claude-opus-5"), "Claude Opus 5");
        assert_eq!(display_name(&alias(Some("openai"), "gpt-5.1")), "GPT-5.1");
        assert_eq!(display_name(&alias(Some("openai"), "gpt-4o")), "GPT-4o");
        assert_eq!(display_name(&alias(Some("xai"), "grok-4")), "Grok 4");
        assert_eq!(
            display_name(&alias(Some("xai"), "grok-code-fast-1")),
            "Grok Code Fast 1"
        );
        assert_eq!(display_name(&alias(None, "qwen3:14b")), "qwen3:14b");
        assert_eq!(provider_label(&alias(None, "qwen3:14b")), "On This Mac");
        assert_eq!(provider_label(&alias(Some("anthropic"), "x")), "Anthropic");
    }

    #[test]
    fn a_conversations_model_wins_over_the_default_and_a_message_over_both() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.conv_dir("conv_A")).unwrap();
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: fast\n  aliases:\n    fast: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n    big: { via: exeat, provider: anthropic, model: claude-opus-4-5 }\n",
        )
        .unwrap();
        assert_eq!(alias_for(&paths, &cfg, "conv_A", None), "fast");

        set_default(&paths, Some("big")).unwrap();
        assert_eq!(effective_default(&paths, &cfg), "big");
        set_default(&paths, Some("gone")).unwrap();
        assert_eq!(
            effective_default(&paths, &cfg),
            "fast",
            "an alias config.yaml dropped"
        );
        set_default(&paths, None).unwrap();
        assert_eq!(stored_default(&paths), None);

        set_conv_alias(&paths, "conv_A", Some("big")).unwrap();
        assert_eq!(alias_for(&paths, &cfg, "conv_A", None), "big");
        assert_eq!(alias_for(&paths, &cfg, "conv_A", Some("fast")), "fast");
        set_conv_alias(&paths, "conv_A", None).unwrap();
        assert_eq!(conv_alias(&paths, &cfg, "conv_A"), None);
    }

    #[test]
    fn legacy_settings_without_source_fall_back_when_their_alias_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: d.path().to_path_buf(),
            socket: d.path().join("s"),
            cache_dir: d.path().join("c"),
        };
        // openai/local-only was a configured local alias and has since been removed.
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/keep\n  aliases:\n    local/keep: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n",
        )
        .unwrap();
        let egress = vec!["openai".to_string()];
        std::fs::create_dir_all(paths.conv_dir("conv_legacy")).unwrap();
        std::fs::write(
            settings_path(&paths),
            b"{\"default_alias\": \"openai/local-only\"}\n",
        )
        .unwrap();
        std::fs::write(
            conv_model_path(&paths, "conv_legacy"),
            b"{\"alias\": \"openai/local-only\"}\n",
        )
        .unwrap();
        assert_eq!(stored_default_source(&paths), None);
        assert_eq!(stored_conv_source(&paths, "conv_legacy"), None);
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &egress),
            "local/keep"
        );
        assert_eq!(effective_default(&paths, &cfg), "local/keep");
        assert_eq!(
            conv_alias_for_egress(&paths, &cfg, "conv_legacy", &egress),
            None
        );
        assert_eq!(
            alias_for_egress(&paths, &cfg, "conv_legacy", None, &egress),
            "local/keep"
        );
    }

    #[test]
    fn removed_config_alias_falls_back_and_never_reroutes_off_machine() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: d.path().to_path_buf(),
            socket: d.path().join("s"),
            cache_dir: d.path().join("c"),
        };
        let cfg: Config = serde_yaml_ng::from_str(
            "models:\n  default: local/keep\n  aliases:\n    local/keep: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n",
        )
        .unwrap();
        let egress = vec!["openai".to_string(), "xai".to_string()];

        // Legacy or config-sourced removed local alias falls back to config.yaml default.
        set_default_with_source(&paths, Some("local/removed"), Some("config")).unwrap();
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &egress),
            "local/keep"
        );

        // Even a legacy stored "local/removed" without default_source falls back.
        set_default(&paths, Some("local/removed")).unwrap();
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &egress),
            "local/keep"
        );

        // A removed config alias whose name starts with an active egress provider prefix
        // ("openai/my-local") must NOT reroute off-machine to OpenAI.
        set_default_with_source(&paths, Some("openai/my-local"), Some("config")).unwrap();
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &egress),
            "local/keep"
        );
        set_conv_alias_with_source(&paths, "conv_1", Some("openai/my-local"), Some("config"))
            .unwrap();
        assert_eq!(conv_alias_for_egress(&paths, &cfg, "conv_1", &egress), None);

        // A genuinely discovered selection ("xai/grok-4") IS preserved while xai is active.
        set_default_with_source(&paths, Some("xai/grok-4"), Some("discovered")).unwrap();
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &egress),
            "xai/grok-4"
        );
        // And falls back if xai is no longer active in egress.
        assert_eq!(
            effective_default_for_egress(&paths, &cfg, &[]),
            "local/keep"
        );
    }

    #[test]
    fn coding_workflow_overrides_win_over_config_and_clear_cleanly() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let cfg: Config = serde_yaml_ng::from_str(
            r#"
models:
  default: local/coder
  aliases:
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: qwen2.5-coder }
workflows:
  coding:
    enabled: always
    max_revisions: 3
    roles:
      reviewer: [anthropic/claude-sonnet-4-5]
"#,
        )
        .unwrap();

        let mut ov = CodingWorkflowOverrides {
            enabled: Some(WorkflowEnabled::Auto),
            max_revisions: Some(4),
            ..Default::default()
        };
        ov.roles
            .insert("reviewer".into(), vec!["openai/gpt-5".into()]);
        save_coding_workflow(&paths, &ov).unwrap();

        let merged = apply(&paths, cfg.clone());
        assert_eq!(merged.workflows.coding.enabled, WorkflowEnabled::Auto);
        assert_eq!(merged.workflows.coding.max_revisions(), 4);
        assert_eq!(merged.workflows.coding.roles.reviewer, vec!["openai/gpt-5"]);

        // Clearing overrides restores config.yaml values.
        save_coding_workflow(&paths, &CodingWorkflowOverrides::default()).unwrap();
        let restored = apply(&paths, cfg);
        assert_eq!(restored.workflows.coding.enabled, WorkflowEnabled::Always);
        assert_eq!(restored.workflows.coding.max_revisions(), 3);
        assert_eq!(
            restored.workflows.coding.roles.reviewer,
            vec!["anthropic/claude-sonnet-4-5"]
        );
    }
}
