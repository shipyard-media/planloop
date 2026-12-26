//! Kip's settings, read and changed from a conversation (kip#99).
//!
//! A Kip run gets two tools. `kip.settings` reads the settings a person can change from
//! chat. `kip.change_settings` checks the changes the person asked for and shows them a card
//! with the current and new value of each: nothing changes until they tap Change, which calls
//! `POST /v1/conversations/{id}/settings-offers/{tc}/apply`. Not Now calls `…/dismiss`.
//!
//! Only these settings can be offered: the default model, the daily usage limit, extra tokens
//! for today, the default coding agent and the person's name. Pairing, devices, connections,
//! allowed websites and software, sign-ins and keys are never read or changed here; the tool
//! says they are changed in Settings.
//!
//! The offer is kept in the conversation's trace (`settings.offer`), and Change applies what
//! the trace holds, never values a device sends. Each offer applies at most once and expires
//! after a day. Every change goes through the same engine call the Settings screens use, so
//! every paired device hears the usual event (`models.default`, `usage`, `profile`,
//! `coding_agents.default`) and then `settings.applied` for the card.

use std::collections::HashSet;
use std::sync::Mutex;

use serde_json::{json, Value};

use planloop_contract::redact_secrets;

use crate::engine::{ApiError, Engine};
use crate::tools::ModelChoice;

pub const KIP_SETTINGS: &str = "kip.settings";
pub const KIP_CHANGE_SETTINGS: &str = "kip.change_settings";

/// At most this many settings on one card.
pub const MAX_CHANGES: usize = 4;
/// A card tapped after this long asks the person to ask again.
pub const OFFER_TTL_SECS: i64 = 24 * 60 * 60;

/// Where every other setting is changed, in the words the tool gives the model.
const ELSEWHERE: &str = "Pairing, paired devices, connections such as GitHub, allowed websites and software, coding agent sign-ins and keys are changed in Settings only, never from a conversation.";

/// A setting Kip can change from a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Setting {
    DefaultModel,
    DailyLimit,
    ExtraToday,
    DefaultCodingAgent,
    YourName,
}

impl Setting {
    pub const ALL: [Setting; 5] = [
        Setting::DefaultModel,
        Setting::DailyLimit,
        Setting::ExtraToday,
        Setting::DefaultCodingAgent,
        Setting::YourName,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Setting::DefaultModel => "default_model",
            Setting::DailyLimit => "daily_limit",
            Setting::ExtraToday => "extra_today",
            Setting::DefaultCodingAgent => "default_coding_agent",
            Setting::YourName => "your_name",
        }
    }

    /// What the card calls it, as Settings does.
    pub fn label(self) -> &'static str {
        match self {
            Setting::DefaultModel => "Default model",
            Setting::DailyLimit => "Daily limit",
            Setting::ExtraToday => "Today's limit",
            Setting::DefaultCodingAgent => "Default coding agent",
            Setting::YourName => "Your name",
        }
    }

    pub fn parse(key: &str) -> Option<Setting> {
        let k = key.trim().to_ascii_lowercase();
        Setting::ALL.into_iter().find(|s| s.key() == k)
    }
}

/// What the settings are now, gathered once for a tool call or a tap.
#[derive(Debug, Clone)]
pub struct Current {
    /// The models this Mac can use, and the app-wide default's alias.
    pub models: Vec<ModelChoice>,
    pub default_alias: Option<String>,
    /// `GET /v1/usage`'s answer, or why it couldn't be read.
    pub usage: Result<Value, String>,
    /// `GET /v1/coding-agents`'s answer, or why it couldn't be read.
    pub agents: Result<Value, String>,
    pub display_name: Option<String>,
}

/// One change, checked: the value to apply and what the card shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub setting: Setting,
    /// What is applied: an alias, a number of tokens, null for the standard limit, an agent
    /// id, a name or null.
    pub value: Value,
    pub from: String,
    pub to: String,
}

impl Change {
    pub fn is_noop(&self) -> bool {
        self.from == self.to
    }

    pub fn json(&self) -> Value {
        json!({
            "setting": self.setting.key(),
            "label": self.setting.label(),
            "value": self.value,
            "from": self.from,
            "to": self.to,
        })
    }
}

/// "2M", "250K", "2.5M": how Kip writes an amount of tokens.
pub fn fmt_tokens(n: u64) -> String {
    let (div, unit) = if n >= 1_000_000_000 {
        (1_000_000_000f64, "B")
    } else if n >= 1_000_000 {
        (1_000_000f64, "M")
    } else if n >= 1_000 {
        (1_000f64, "K")
    } else {
        return n.to_string();
    };
    let v = n as f64 / div;
    // Three significant digits at most, trailing zeros dropped.
    let decimals = if v >= 100.0 {
        0
    } else if v >= 10.0 {
        1
    } else {
        2
    };
    let s = format!("{v:.decimals$}");
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    };
    format!("{s}{unit}")
}

fn tokens_text(n: u64) -> String {
    format!("{} tokens", fmt_tokens(n))
}

/// A whole number of tokens from `3000000`, `"3,000,000"`, `"3M"` or `"250k"`.
pub fn parse_tokens(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return (f.is_finite() && f >= 0.0 && f.fract() == 0.0).then_some(f as u64);
    }
    let s = v
        .as_str()?
        .trim()
        .to_ascii_lowercase()
        .replace([',', '_', ' '], "");
    let s = s.strip_suffix("tokens").unwrap_or(&s).to_string();
    let (num, mult) = match s.chars().last()? {
        'k' => (&s[..s.len() - 1], 1_000f64),
        'm' => (&s[..s.len() - 1], 1_000_000f64),
        'b' => (&s[..s.len() - 1], 1_000_000_000f64),
        _ => (s.as_str(), 1f64),
    };
    let f: f64 = num.parse().ok()?;
    let total = (f * mult).round();
    (f.is_finite() && f >= 0.0 && total <= u64::MAX as f64).then_some(total as u64)
}

fn is_standard_word(v: &Value) -> bool {
    v.is_null()
        || v.as_str().is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "standard" | "default" | "reset"
            )
        })
}

fn model_name(cur: &Current, alias: Option<&str>) -> String {
    match alias {
        Some(a) => cur
            .models
            .iter()
            .find(|m| m.alias == a)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| a.to_string()),
        None => "Not set".into(),
    }
}

fn usage(cur: &Current) -> Result<&Value, String> {
    match &cur.usage {
        Ok(u) if u["available"] == json!(true) => Ok(u),
        Ok(_) => Err("This Mac doesn't keep a daily limit, so there is nothing to change.".into()),
        Err(e) => Err(e.clone()),
    }
}

fn bounds(u: &Value) -> (u64, u64) {
    (
        u["min_tokens"].as_u64().unwrap_or(10_000),
        u["max_tokens"].as_u64().unwrap_or(1_000_000_000),
    )
}

fn in_bounds(n: u64, u: &Value) -> Result<u64, String> {
    let (lo, hi) = bounds(u);
    if (lo..=hi).contains(&n) {
        Ok(n)
    } else {
        Err(format!(
            "Choose an amount between {} and {} tokens.",
            fmt_tokens(lo),
            fmt_tokens(hi)
        ))
    }
}

fn daily_text(u: &Value, daily: Option<u64>) -> String {
    let standard = u["standard_limit"].as_u64();
    match daily {
        Some(n) if Some(n) == standard => format!("{} (Standard)", tokens_text(n)),
        Some(n) => tokens_text(n),
        None => "No limit".into(),
    }
}

fn added_agents(agents: &Value) -> Vec<(String, String)> {
    agents["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["state"] == json!("added"))
        .filter_map(|a| {
            Some((
                a["id"].as_str()?.to_string(),
                a["name"].as_str().unwrap_or_default().to_string(),
            ))
        })
        .collect()
}

fn agent_name(agents: &Value, id: &str) -> String {
    agents["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["id"] == json!(id))
        .and_then(|a| a["name"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| crate::tools::agent_display_name(id))
}

/// The models a `kip.change_settings` request names.
pub fn models_asked(args: &Value) -> Vec<&str> {
    let changes = args["changes"].as_array().map(Vec::as_slice);
    changes
        .unwrap_or_default()
        .iter()
        .filter(|c| c["setting"] == Setting::DefaultModel.key())
        .filter_map(|c| c["value"].as_str())
        .collect()
}

/// Checks one requested change against the settings as they are. `value` may be absent only
/// for `extra_today` (as much again as the daily limit, like Raise for Today). The words of an
/// error are for the model to pass on.
pub fn check(setting: Setting, value: Option<&Value>, cur: &Current) -> Result<Change, String> {
    let missing = || format!("Say what to change {} to.", setting.label().to_lowercase());
    match setting {
        Setting::DefaultModel => {
            let asked = value.and_then(Value::as_str).ok_or_else(missing)?;
            let Some(m) = crate::tools::Toolbox::kip_model(&cur.models, asked) else {
                let names: Vec<&str> = cur.models.iter().map(|m| m.name.as_str()).collect();
                return Err(if names.is_empty() {
                    "No models are set up on this Mac right now.".into()
                } else {
                    format!(
                        "That model isn't set up on this Mac. The ones that are: {}.",
                        names.join(", ")
                    )
                });
            };
            Ok(Change {
                setting,
                value: json!(m.alias),
                from: model_name(cur, cur.default_alias.as_deref()),
                to: m.name.clone(),
            })
        }
        Setting::DailyLimit => {
            let u = usage(cur)?;
            let v = value.ok_or_else(missing)?;
            let daily = u["daily_limit"].as_u64();
            let (value, new) = if is_standard_word(v) {
                (Value::Null, u["standard_limit"].as_u64())
            } else {
                let n = parse_tokens(v).ok_or_else(|| {
                    "Give the daily limit as a number of tokens, or \"standard\".".to_string()
                })?;
                let n = in_bounds(n, u)?;
                (json!(n), Some(n))
            };
            Ok(Change {
                setting,
                value,
                from: daily_text(u, daily),
                to: match new {
                    Some(n) => daily_text(u, Some(n)),
                    None => "Standard".into(),
                },
            })
        }
        Setting::ExtraToday => {
            let u = usage(cur)?;
            let today = u["limit"].as_u64().ok_or_else(|| {
                "There is no daily limit right now, so there is nothing to raise.".to_string()
            })?;
            let add = match value.filter(|v| !v.is_null()) {
                Some(v) => parse_tokens(v).ok_or_else(|| {
                    "Give the extra amount for today as a number of tokens.".to_string()
                })?,
                // As much again: what Raise for Today adds.
                None => u["daily_limit"].as_u64().unwrap_or(today),
            };
            let add = in_bounds(add, u)?;
            Ok(Change {
                setting,
                value: json!(add),
                from: tokens_text(today),
                to: format!(
                    "{} (+{} for today)",
                    tokens_text(today.saturating_add(add)),
                    fmt_tokens(add)
                ),
            })
        }
        Setting::DefaultCodingAgent => {
            let agents = cur.agents.as_ref().map_err(String::clone)?;
            let asked = value.and_then(Value::as_str).ok_or_else(missing)?;
            let a = asked.trim().to_ascii_lowercase();
            let added = added_agents(agents);
            let Some((id, name)) = added
                .iter()
                .find(|(id, name)| id.to_ascii_lowercase() == a || name.to_ascii_lowercase() == a)
            else {
                let names: Vec<&str> = added.iter().map(|(_, n)| n.as_str()).collect();
                return Err(if names.is_empty() {
                    "No coding agents are added on this Mac yet. They're added in Settings on the Mac.".into()
                } else {
                    format!(
                        "That coding agent isn't added on this Mac. The ones that are: {}. Others are added in Settings on the Mac.",
                        names.join(", ")
                    )
                });
            };
            let current = agents["default"].as_str().unwrap_or("");
            Ok(Change {
                setting,
                value: json!(id),
                from: agent_name(agents, current),
                to: name.clone(),
            })
        }
        Setting::YourName => {
            let v = value.ok_or_else(missing)?;
            let name = if v.is_null() {
                None
            } else if v.is_string() {
                crate::profile::clean_display_name(v).map_err(|e| e.1)?
            } else {
                return Err("Give the name as text.".into());
            };
            let show = |n: Option<&str>| n.map(str::to_string).unwrap_or_else(|| "Not set".into());
            Ok(Change {
                setting,
                value: json!(name),
                from: show(cur.display_name.as_deref()),
                to: show(name.as_deref()),
            })
        }
    }
}

/// The changes a `kip.change_settings` call asks for, checked. A change to what a setting
/// already is, or a setting named twice, is refused, so the card shows only real changes.
pub fn check_request(args: &Value, cur: &Current) -> Result<Vec<Change>, String> {
    let list = args["changes"]
        .as_array()
        .filter(|l| !l.is_empty())
        .ok_or_else(|| "Name at least one setting to change.".to_string())?;
    if list.len() > MAX_CHANGES {
        return Err(format!("Offer at most {MAX_CHANGES} changes at once."));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in list {
        let key = item["setting"].as_str().unwrap_or("");
        let Some(setting) = Setting::parse(key) else {
            return Err(format!(
                "Kip can't change that from a conversation. It can change: {}. {ELSEWHERE}",
                Setting::ALL.map(|s| s.label().to_lowercase()).join(", ")
            ));
        };
        if !seen.insert(setting) {
            return Err(format!("{} is named twice.", setting.label()));
        }
        let change = check(setting, item.get("value"), cur)?;
        if change.is_noop() {
            return Err(format!("{} is already {}.", setting.label(), change.to));
        }
        out.push(change);
    }
    Ok(out)
}

/// What `kip.settings` tells the model.
pub fn describe(cur: &Current) -> String {
    let mut lines = vec!["Kip's settings now:".to_string()];
    lines.push(format!(
        "- Default model (default_model): {}. New conversations start with it.",
        model_name(cur, cur.default_alias.as_deref())
    ));
    if !cur.models.is_empty() {
        let names: Vec<&str> = cur.models.iter().map(|m| m.name.as_str()).collect();
        lines.push(format!(
            "  Models set up on this Mac: {}.",
            names.join(", ")
        ));
    }
    match usage(cur) {
        Ok(u) => {
            let daily = u["daily_limit"].as_u64();
            lines.push(format!(
                "- Daily limit (daily_limit): {}.",
                daily_text(u, daily)
            ));
            if let Some(today) = u["limit"].as_u64() {
                let used = u["used"].as_u64().unwrap_or(0);
                let raised = u["raised_today"].as_u64().unwrap_or(0);
                let mut l = format!(
                    "- Today's limit (extra_today): {}, {} used so far",
                    tokens_text(today),
                    fmt_tokens(used)
                );
                if raised > 0 {
                    l.push_str(&format!(
                        ", including {} extra for today",
                        fmt_tokens(raised)
                    ));
                }
                l.push_str(". extra_today adds tokens for today only.");
                lines.push(l);
            }
            let (lo, hi) = bounds(u);
            lines.push(format!(
                "  A limit or an extra amount is between {} and {} tokens.",
                fmt_tokens(lo),
                fmt_tokens(hi)
            ));
        }
        Err(e) => lines.push(format!("- Daily limit: can't be read right now ({e})")),
    }
    match &cur.agents {
        Ok(a) => {
            let current = a["default"].as_str().unwrap_or("");
            lines.push(format!(
                "- Default coding agent (default_coding_agent): {}.",
                agent_name(a, current)
            ));
            let names: Vec<String> = added_agents(a).into_iter().map(|(_, n)| n).collect();
            if !names.is_empty() {
                lines.push(format!("  Added on this Mac: {}.", names.join(", ")));
            }
        }
        Err(e) => lines.push(format!(
            "- Default coding agent: can't be read right now ({e})"
        )),
    }
    lines.push(format!(
        "- Your name (your_name): {}.",
        cur.display_name.as_deref().unwrap_or("Not set")
    ));
    lines.push(String::new());
    lines.push(format!("To change any of these, call kip__change_settings: Kip shows the user a card with the old and new values, and nothing changes until they tap Change. {ELSEWHERE}"));
    lines.join("\n")
}

/// Where an offer stands.
#[derive(Debug, Clone, PartialEq)]
pub enum OfferState {
    /// Waiting for a tap: the requested changes, when the offer was made, the settings an
    /// earlier tap already changed (skipped on Try Again), and for `extra_today` when the day
    /// it was offered for ends.
    Open {
        changes: Vec<(Setting, Value)>,
        ts: String,
        done: Vec<Setting>,
        resets_at: Option<String>,
    },
    /// A tap is applying it, or one stopped part way and couldn't record what landed: never
    /// applied again, so an extra amount for today is never added twice.
    Busy,
    Applied,
    Dismissed,
    Missing,
}

/// The offers a conversation has made and where each stands, kept beside its trace in
/// `sessions/<conv>/settings-offers.json` as `{"tc_…": {"ts", "changes", "state"}}`. The trace
/// keeps the `settings.offer` itself; taps come after the run has ended, so they are kept here.
pub fn offers_path(paths: &crate::paths::Paths, conv: &str) -> std::path::PathBuf {
    paths.conv_dir(conv).join("settings-offers.json")
}

/// Only the newest offers are kept.
const KEEP_OFFERS: usize = 20;

static OFFERS_WRITE: Mutex<()> = Mutex::new(());

fn read_offers(path: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Changes one offer in the file: `edit` gets the current entry (Null when missing).
fn edit_offer(
    path: &std::path::Path,
    tc: &str,
    edit: impl FnOnce(&mut Value),
) -> Result<(), String> {
    let _guard = OFFERS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_offers(path);
    let mut entry = all.remove(tc).unwrap_or(Value::Null);
    edit(&mut entry);
    if !entry.is_null() {
        all.insert(tc.to_string(), entry);
    }
    if all.len() > KEEP_OFFERS {
        let mut by_age: Vec<(String, String)> = all
            .iter()
            .map(|(k, v)| (v["ts"].as_str().unwrap_or("").to_string(), k.clone()))
            .collect();
        by_age.sort();
        for (_, k) in by_age.into_iter().take(all.len() - KEEP_OFFERS) {
            all.remove(&k);
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(all)).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    crate::util::atomic_write(path, &bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Moves offer `tc` to `to` only if its state is one of `from` (a missing state reads as
/// `open`), merging `extra` into it. False when it was in another state, so a Not Now and a
/// Change that race can never both win.
fn move_offer(
    path: &std::path::Path,
    tc: &str,
    from: &[&str],
    to: &str,
    extra: Value,
) -> Result<bool, String> {
    let mut moved = false;
    edit_offer(path, tc, |e| {
        if e.is_null() {
            return;
        }
        let now = e["state"].as_str().unwrap_or("open");
        if from.contains(&now) {
            e["state"] = json!(to);
            for (k, v) in extra.as_object().into_iter().flatten() {
                e[k] = v.clone();
            }
            moved = true;
        }
    })?;
    Ok(moved)
}

/// Finds the offer `tc` in a conversation's offers file.
pub fn offer_state(offers: &serde_json::Map<String, Value>, tc: &str) -> OfferState {
    let Some(e) = offers.get(tc) else {
        return OfferState::Missing;
    };
    match e["state"].as_str() {
        Some("applied") => OfferState::Applied,
        Some("dismissed") => OfferState::Dismissed,
        Some("applying") => OfferState::Busy,
        _ => OfferState::Open {
            changes: e["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| {
                    let s = Setting::parse(c["setting"].as_str()?)?;
                    Some((s, c["value"].clone()))
                })
                .collect(),
            ts: e["ts"].as_str().unwrap_or_default().to_string(),
            done: e["done"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|k| Setting::parse(k.as_str()?))
                .collect(),
            resets_at: e["resets_at"].as_str().map(str::to_string),
        },
    }
}

/// Not Now on offer `tc`, under the same guard as Change, so the two never race. `Ok(true)`
/// when it was put away now or already, 409 while a Change is applying it or after it changed
/// something.
pub fn dismiss_offer(path: &std::path::Path, key: String, tc: &str) -> Result<bool, ApiError> {
    let Some(_guard) = Applying::start(key) else {
        return Err(ApiError::new(
            409,
            "These settings are being changed right now.",
        ));
    };
    match offer_state(&read_offers(path), tc) {
        OfferState::Missing => Err(ApiError::new(404, "unknown settings card")),
        OfferState::Dismissed => Ok(false),
        OfferState::Applied => Err(ApiError::new(409, "These settings were changed already.")),
        // Holding the guard, a busy offer is one a tap left behind (the daemon stopped, or
        // what landed couldn't be recorded): it can be put away, never applied again.
        OfferState::Open { .. } | OfferState::Busy => {
            let moved = move_offer(path, tc, &["open", "applying"], "dismissed", json!({}))
                .map_err(|e| ApiError::new(500, redact_secrets(&e)))?;
            if moved {
                Ok(true)
            } else {
                Err(ApiError::new(409, "These settings were changed already."))
            }
        }
    }
}

/// True when an offer made at `ts` is too old to apply at `now`.
pub fn expired(ts: &str, now: jiff::Timestamp) -> bool {
    match ts.parse::<jiff::Timestamp>() {
        Ok(t) => now.as_second() - t.as_second() > OFFER_TTL_SECS,
        Err(_) => true,
    }
}

/// Taps being applied now, by `conv/tc`, so two devices tapping Change at once apply it once.
static APPLYING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

struct Applying(String);

impl Applying {
    fn start(key: String) -> Option<Applying> {
        let mut set = APPLYING.lock().unwrap_or_else(|e| e.into_inner());
        // Not `then_some`: it would build (and drop, so unlock) an `Applying` even when the
        // key is taken, while this lock is held.
        if set.get_or_insert_with(HashSet::new).insert(key.clone()) {
            Some(Applying(key))
        } else {
            None
        }
    }
}

impl Drop for Applying {
    fn drop(&mut self) {
        let mut set = APPLYING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = set.as_mut() {
            s.remove(&self.0);
        }
    }
}

pub fn kip_settings_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(KIP_SETTINGS),
        "description": "Read Kip's settings that can be changed from a conversation: the default model, the daily usage limit and today's limit, the default coding agent and the user's name. Use it before offering a change, and when they ask what a setting is.",
        "parameters": {"type": "object", "properties": {}}
    }})
}

pub fn kip_change_settings_spec() -> Value {
    let keys: Vec<&str> = Setting::ALL.iter().map(|s| s.key()).collect();
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(KIP_CHANGE_SETTINGS),
        "description": "Show the user a card that changes some of Kip's settings when they tap Change. Use it only when they ask for the change. Nothing changes until they tap. default_model: a model's name or alias. daily_limit: tokens a day, or \"standard\". extra_today: tokens to add for today only (leave value out for as much again as the daily limit). default_coding_agent: an added agent's name. your_name: their name, or null to clear it.",
        "parameters": {"type": "object", "required": ["changes"], "properties": {
            "changes": {"type": "array", "minItems": 1, "maxItems": MAX_CHANGES, "items": {
                "type": "object", "required": ["setting"], "properties": {
                    "setting": {"type": "string", "enum": keys},
                    "value": {"description": "The new value.", "type": ["string", "integer", "null"]}
                }
            }}
        }}
    }})
}

pub const NOTES: &str = "When the user asks to change one of Kip's settings (the default model, the daily limit, extra tokens for today, the default coding agent or their name), check it with kip__settings, then call kip__change_settings. Kip shows them a card with the old and new values; nothing changes until they tap Change, so don't say it has changed before then. Never offer a change they didn't ask for. Other settings, and anything about keys or sign-ins, are changed in Settings: tell them where with kip__guide.";

impl Engine {
    /// The settings as they are now. `models` is the run's list when there is one.
    pub(crate) async fn current_settings(&self, models: Option<&[ModelChoice]>) -> Current {
        let cfg = self.load_config().ok();
        let models = match (models, &cfg) {
            (Some(m), _) => m.to_vec(),
            (None, Some(c)) => self.model_choices(c).await,
            (None, None) => vec![],
        };
        let default_alias = match &cfg {
            Some(c) => {
                let egress = self.egress_providers(c).await;
                Some(self.default_alias(c, &egress).await)
            }
            None => None,
        };
        let (usage, agents) = tokio::join!(self.usage(), self.coding_agents());
        Current {
            models,
            default_alias,
            usage: usage.map_err(|e| e.1),
            // In plain words: the engine's own reason names parts of Kip people never see.
            agents: agents.map_err(|_| {
                "Coding agents can't be read right now. Make sure Kip is running on your Mac."
                    .to_string()
            }),
            display_name: crate::settings::stored_display_name(&self.paths),
        }
    }

    /// `kip.settings` and `kip.change_settings`: (ok, summary for the trace, text for the model).
    pub(crate) async fn kip_settings_tool(
        &self,
        conv: &str,
        run: &str,
        tc: &str,
        tool: &str,
        args: &Value,
        models: &[ModelChoice],
    ) -> (bool, String, String) {
        let cur = self.current_settings(Some(models)).await;
        if tool == KIP_SETTINGS {
            return (true, "read".into(), describe(&cur));
        }
        let changes = match check_request(args, &cur) {
            Ok(c) => c,
            Err(e) => return (false, "not offered".into(), e),
        };
        let list: Vec<Value> = changes.iter().map(Change::json).collect();
        let fields = json!({"tc": tc, "changes": list});
        let path = offers_path(&self.paths, conv);
        let mut entry = json!({"ts": crate::util::now_ts(), "changes": list, "state": "open"});
        if changes.iter().any(|c| c.setting == Setting::ExtraToday) {
            // "For today" means the day it was offered on; Change after it ends is refused.
            if let Ok(u) = &cur.usage {
                entry["resets_at"] = u["resets_at"].clone();
            }
        }
        let kept = edit_offer(&path, tc, |e| *e = entry);
        let traced = kept.and_then(|()| {
            self.append(conv, run, "settings.offer", fields.clone())
                .map(|_| ())
                .inspect_err(|_| {
                    // Not offered, so it can't be applied either.
                    let _ = move_offer(&path, tc, &["open"], "dismissed", json!({}));
                })
        });
        if let Err(e) = traced {
            return (
                false,
                "not offered".into(),
                format!(
                    "Error: the card couldn't be shown ({}).",
                    redact_secrets(&e)
                ),
            );
        }
        let mut ev = json!({"type": "settings.offer", "conv": conv, "run": run});
        for (k, v) in fields.as_object().into_iter().flatten() {
            ev[k] = v.clone();
        }
        self.emit(conv, run, ev);
        let what: Vec<String> = changes
            .iter()
            .map(|c| {
                format!(
                    "{} from {} to {}",
                    c.setting.label().to_lowercase(),
                    c.from,
                    c.to
                )
            })
            .collect();
        (
            true,
            "offered".into(),
            format!(
                "Kip now shows the user a card to change {}. Nothing changes until they tap Change. Tell them that in one short sentence.",
                what.join(", and ")
            ),
        )
    }

    fn settings_offers(
        &self,
        conv: &str,
        tc: &str,
    ) -> Result<serde_json::Map<String, Value>, ApiError> {
        if !crate::engine::valid_id("conv_", conv) || !self.paths.conv_dir(conv).is_dir() {
            return Err(ApiError::new(404, format!("unknown conversation {conv}")));
        }
        if !crate::engine::valid_id("tc_", tc) {
            return Err(ApiError::new(404, "unknown settings card"));
        }
        Ok(read_offers(&offers_path(&self.paths, conv)))
    }

    async fn apply_change(&self, c: &Change) -> Result<(), ApiError> {
        match c.setting {
            Setting::DefaultModel => {
                self.set_default_model(c.value.as_str()).await?;
            }
            Setting::DailyLimit => {
                self.set_usage_limit(c.value.as_u64()).await?;
            }
            Setting::ExtraToday => {
                let n = c
                    .value
                    .as_u64()
                    .ok_or_else(|| ApiError::new(400, "no amount to add"))?;
                self.raise_usage_limit(n).await?;
            }
            Setting::DefaultCodingAgent => {
                self.set_default_agent(c.value.as_str()).await?;
            }
            Setting::YourName => {
                self.set_profile(None, &json!({"display_name": c.value}))
                    .await?;
            }
        }
        Ok(())
    }

    /// `POST /v1/conversations/{id}/settings-offers/{tc}/apply`: the person tapped Change.
    /// Applies what the offer in the trace holds, checked again against the settings as they
    /// are now, and answers `{ok, changes, error?}`.
    pub async fn apply_settings_offer(&self, conv: &str, tc: &str) -> Result<Value, ApiError> {
        let Some(_guard) = Applying::start(format!("{conv}/{tc}")) else {
            return Err(ApiError::new(
                409,
                "These settings are being changed right now.",
            ));
        };
        // Read under the guard, so a tap that just finished is seen.
        let offers = self.settings_offers(conv, tc)?;
        let (requested, ts, already, resets_at) = match offer_state(&offers, tc) {
            OfferState::Open {
                changes,
                ts,
                done,
                resets_at,
            } => (changes, ts, done, resets_at),
            // Under the guard, so no tap is running: an earlier one stopped part way.
            OfferState::Busy => {
                return Err(ApiError::new(
                    409,
                    "This card stopped part way. Ask Kip again.",
                ))
            }
            OfferState::Applied => {
                return Err(ApiError::new(409, "These settings were changed already."))
            }
            OfferState::Dismissed => {
                return Err(ApiError::new(410, "This card was put away. Ask Kip again."))
            }
            OfferState::Missing => return Err(ApiError::new(404, "unknown settings card")),
        };
        if expired(&ts, jiff::Timestamp::now()) {
            return Err(ApiError::new(
                410,
                "This card is more than a day old. Ask Kip again.",
            ));
        }
        let cur = self.current_settings(None).await;
        let todo: Vec<(Setting, Value)> = requested
            .into_iter()
            .filter(|(s, _)| !already.contains(s))
            .collect();
        if todo.iter().any(|(s, _)| *s == Setting::ExtraToday) {
            let now = cur
                .usage
                .as_ref()
                .ok()
                .and_then(|u| u["resets_at"].as_str());
            // When usage can't be read, `check` below says why.
            if resets_at.is_some() && now.is_some() && now != resets_at.as_deref() {
                return Err(ApiError::new(
                    410,
                    "This card was for a day that's over. Ask Kip again.",
                ));
            }
        }
        // Check every change before applying any, so a stale card changes nothing.
        let mut checked = Vec::new();
        for (setting, value) in &todo {
            let v = (!value.is_null()
                || matches!(setting, Setting::DailyLimit | Setting::YourName))
            .then_some(value);
            checked.push(check(*setting, v, &cur).map_err(|e| ApiError::new(409, e))?);
        }
        let path = offers_path(&self.paths, conv);
        let storage = |e: String| ApiError::new(500, redact_secrets(&e));
        // Marked before anything changes: if what lands can't be recorded afterwards, the
        // offer stays busy and is never applied twice.
        if !move_offer(&path, tc, &["open"], "applying", json!({})).map_err(storage)? {
            return Err(ApiError::new(409, "These settings were changed already."));
        }
        let mut landed: Vec<Setting> = already.clone();
        let mut changed = Vec::new();
        let mut error = None;
        for c in &checked {
            if c.is_noop() {
                landed.push(c.setting);
                continue;
            }
            match self.apply_change(c).await {
                Ok(()) => {
                    landed.push(c.setting);
                    changed.push(c.json());
                }
                Err(e) => {
                    error = Some(e.1);
                    break;
                }
            }
        }
        let ok = error.is_none();
        let mut fields = json!({"tc": tc, "ok": ok, "changes": changed});
        if let Some(e) = &error {
            fields["error"] = json!(e);
        }
        if ok {
            let extra = json!({"applied": fields, "applied_at": crate::util::now_ts()});
            move_offer(&path, tc, &["applying"], "applied", extra).map_err(storage)?;
        } else {
            // Try Again applies the rest, skipping what already changed.
            let keys: Vec<&str> = landed.iter().map(|s| s.key()).collect();
            move_offer(&path, tc, &["applying"], "open", json!({"done": keys})).map_err(storage)?;
        }
        let mut ev = json!({"type": "settings.applied", "conv": conv});
        for (k, v) in fields.as_object().into_iter().flatten() {
            ev[k] = v.clone();
        }
        self.emit(conv, "", ev);
        Ok(fields)
    }

    /// `POST /v1/conversations/{id}/settings-offers/{tc}/dismiss`: Not Now. Every device puts
    /// the card away, and a later Change is refused.
    pub async fn dismiss_settings_offer(&self, conv: &str, tc: &str) -> Result<Value, ApiError> {
        self.settings_offers(conv, tc)?;
        let now = dismiss_offer(&offers_path(&self.paths, conv), format!("{conv}/{tc}"), tc)?;
        if now {
            self.emit(
                conv,
                "",
                json!({"type": "settings.dismissed", "conv": conv, "tc": tc}),
            );
        }
        Ok(json!({"tc": tc, "dismissed": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Vec<ModelChoice> {
        vec![
            ModelChoice {
                alias: "local/coder".into(),
                name: "Qwen Coder".into(),
                provider: "On This Mac".into(),
            },
            ModelChoice {
                alias: "anthropic/claude-opus-5-5".into(),
                name: "Claude Opus 5.5".into(),
                provider: "Anthropic".into(),
            },
        ]
    }

    fn cur() -> Current {
        Current {
            models: models(),
            default_alias: Some("local/coder".into()),
            usage: Ok(json!({
                "available": true, "used": 1_000_000, "limit": 2_400_000,
                "daily_limit": 2_000_000, "standard_limit": 400_000, "raised_today": 400_000,
                "min_tokens": 10_000, "max_tokens": 1_000_000_000u64,
            })),
            agents: Ok(json!({"default": "grok", "agents": [
                {"id": "grok", "name": "Grok Build", "state": "added"},
                {"id": "claude", "name": "Claude Code", "state": "added"},
                {"id": "codex", "name": "Codex", "state": "not_added"},
            ]})),
            display_name: Some("Todd".into()),
        }
    }

    #[test]
    fn tokens_read_and_write_the_way_kip_shows_them() {
        assert_eq!(fmt_tokens(2_000_000), "2M");
        assert_eq!(fmt_tokens(2_500_000), "2.5M");
        assert_eq!(fmt_tokens(250_000), "250K");
        assert_eq!(fmt_tokens(10_000), "10K");
        assert_eq!(fmt_tokens(1_000_000_000), "1B");
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(parse_tokens(&json!(3_000_000)), Some(3_000_000));
        assert_eq!(parse_tokens(&json!("3,000,000")), Some(3_000_000));
        assert_eq!(parse_tokens(&json!("3M")), Some(3_000_000));
        assert_eq!(parse_tokens(&json!("2.5m tokens")), Some(2_500_000));
        assert_eq!(parse_tokens(&json!("250k")), Some(250_000));
        assert_eq!(parse_tokens(&json!("lots")), None);
        assert_eq!(parse_tokens(&json!(-5)), None);
        assert_eq!(parse_tokens(&json!(1.5)), None);
    }

    #[test]
    fn each_setting_reports_its_old_and_new_value() {
        let c = cur();
        let m = check(Setting::DefaultModel, Some(&json!("claude opus 5.5")), &c).unwrap();
        assert_eq!(m.value, json!("anthropic/claude-opus-5-5"));
        assert_eq!(
            (m.from.as_str(), m.to.as_str()),
            ("Qwen Coder", "Claude Opus 5.5")
        );

        let l = check(Setting::DailyLimit, Some(&json!("3M")), &c).unwrap();
        assert_eq!(l.value, json!(3_000_000));
        assert_eq!((l.from.as_str(), l.to.as_str()), ("2M tokens", "3M tokens"));

        let s = check(Setting::DailyLimit, Some(&json!("standard")), &c).unwrap();
        assert_eq!(s.value, Value::Null);
        assert_eq!(s.to, "400K tokens (Standard)");

        let x = check(Setting::ExtraToday, None, &c).unwrap();
        assert_eq!(
            x.value,
            json!(2_000_000),
            "as much again as the daily limit"
        );
        assert_eq!(x.from, "2.4M tokens");
        assert_eq!(x.to, "4.4M tokens (+2M for today)");

        let a = check(Setting::DefaultCodingAgent, Some(&json!("Claude Code")), &c).unwrap();
        assert_eq!(a.value, json!("claude"));
        assert_eq!(
            (a.from.as_str(), a.to.as_str()),
            ("Grok Build", "Claude Code")
        );

        let n = check(Setting::YourName, Some(&json!("  Todd   W ")), &c).unwrap();
        assert_eq!(n.value, json!("Todd W"));
        let cleared = check(Setting::YourName, Some(&Value::Null), &c).unwrap();
        assert_eq!(cleared.to, "Not set");
    }

    #[test]
    fn invalid_values_are_refused_in_plain_words() {
        let c = cur();
        let e = check(Setting::DefaultModel, Some(&json!("gpt-9")), &c).unwrap_err();
        assert!(
            e.contains("isn't set up on this Mac") && e.contains("Claude Opus 5.5"),
            "{e}"
        );
        let e = check(Setting::DailyLimit, Some(&json!(5)), &c).unwrap_err();
        assert_eq!(e, "Choose an amount between 10K and 1B tokens.");
        let e = check(Setting::DailyLimit, Some(&json!("lots")), &c).unwrap_err();
        assert!(e.contains("number of tokens"), "{e}");
        let e = check(Setting::DefaultCodingAgent, Some(&json!("Codex")), &c).unwrap_err();
        assert!(e.contains("isn't added on this Mac"), "{e}");
        let e = check(Setting::YourName, Some(&json!("x".repeat(65))), &c).unwrap_err();
        assert!(e.contains("64"), "{e}");
        let mut down = cur();
        down.usage = Err("Today's usage can't be read right now.".into());
        assert!(check(Setting::DailyLimit, Some(&json!(3_000_000)), &down).is_err());
    }

    #[test]
    fn a_request_offers_only_real_changes_to_settings_it_may_touch() {
        let c = cur();
        let ok = check_request(
            &json!({"changes": [
                {"setting": "daily_limit", "value": 3_000_000},
                {"setting": "default_coding_agent", "value": "claude"},
            ]}),
            &c,
        )
        .unwrap();
        assert_eq!(ok.len(), 2);

        for (args, want) in [
            (json!({}), "at least one"),
            (json!({"changes": []}), "at least one"),
            (
                json!({"changes": [{"setting": "api_key", "value": "x"}]}),
                "can't change that",
            ),
            (
                json!({"changes": [{"setting": "paired_devices", "value": null}]}),
                "Settings only",
            ),
            (
                json!({"changes": [{"setting": "default_model", "value": "Qwen Coder"}]}),
                "already",
            ),
            (
                json!({"changes": [
                    {"setting": "your_name", "value": "A"},
                    {"setting": "your_name", "value": "B"},
                ]}),
                "twice",
            ),
            (
                json!({"changes": [
                    {"setting": "your_name", "value": "A"},
                    {"setting": "daily_limit", "value": 1_000_000},
                    {"setting": "extra_today"},
                    {"setting": "default_model", "value": "Claude Opus 5.5"},
                    {"setting": "default_coding_agent", "value": "Claude Code"},
                ]}),
                "at most",
            ),
        ] {
            let e = check_request(&args, &c).unwrap_err();
            assert!(e.contains(want), "{args}: {e}");
        }
    }

    #[test]
    fn the_description_names_values_and_hides_the_building_blocks() {
        let text = describe(&cur());
        assert!(
            text.contains("Default model (default_model): Qwen Coder"),
            "{text}"
        );
        assert!(
            text.contains("Daily limit (daily_limit): 2M tokens"),
            "{text}"
        );
        assert!(
            text.contains(
                "Today's limit (extra_today): 2.4M tokens, 1M used so far, including 400K extra"
            ),
            "{text}"
        );
        assert!(
            text.contains("Default coding agent (default_coding_agent): Grok Build"),
            "{text}"
        );
        assert!(
            text.contains("Added on this Mac: Grok Build, Claude Code."),
            "{text}"
        );
        assert!(!text.contains("Codex"), "only agents that are added");
        assert!(text.contains("Your name (your_name): Todd"), "{text}");
        let low = text.to_lowercase();
        for word in ["planloop", "exeat", "musterbook", "sandbox"] {
            assert!(!low.contains(word), "{word} in {text}");
        }
    }

    #[test]
    fn an_offer_applies_once_and_not_after_it_is_put_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings-offers.json");
        let read = || read_offers(&path);
        assert_eq!(offer_state(&read(), "tc_abcd"), OfferState::Missing);
        edit_offer(&path, "tc_abcd", |e| {
            *e = json!({"ts": "2026-12-22T10:00:00Z", "state": "open",
                "resets_at": "2026-12-23T00:00:00Z",
                "changes": [{"setting": "extra_today", "value": 3_000_000},
                            {"setting": "your_name", "value": "Todd"}]});
        })
        .unwrap();
        assert_eq!(
            offer_state(&read(), "tc_abcd"),
            OfferState::Open {
                changes: vec![
                    (Setting::ExtraToday, json!(3_000_000)),
                    (Setting::YourName, json!("Todd"))
                ],
                ts: "2026-12-22T10:00:00Z".into(),
                done: vec![],
                resets_at: Some("2026-12-23T00:00:00Z".into()),
            }
        );
        // A tap marks it busy before anything changes; a second tap can't take it.
        assert!(move_offer(&path, "tc_abcd", &["open"], "applying", json!({})).unwrap());
        assert_eq!(offer_state(&read(), "tc_abcd"), OfferState::Busy);
        assert!(!move_offer(&path, "tc_abcd", &["open"], "applying", json!({})).unwrap());
        // Part landed: it opens again, remembering what changed so Try Again skips it.
        assert!(move_offer(
            &path,
            "tc_abcd",
            &["applying"],
            "open",
            json!({"done": ["extra_today"]})
        )
        .unwrap());
        match offer_state(&read(), "tc_abcd") {
            OfferState::Open { done, .. } => assert_eq!(done, vec![Setting::ExtraToday]),
            other => panic!("{other:?}"),
        }
        assert!(move_offer(&path, "tc_abcd", &["open"], "applying", json!({})).unwrap());
        assert!(move_offer(&path, "tc_abcd", &["applying"], "applied", json!({})).unwrap());
        assert_eq!(offer_state(&read(), "tc_abcd"), OfferState::Applied);
        // Not Now after Change changes nothing.
        assert!(!move_offer(&path, "tc_abcd", &["open"], "dismissed", json!({})).unwrap());
        assert_eq!(offer_state(&read(), "tc_abcd"), OfferState::Applied);
        // A missing offer is never created by a move.
        assert!(!move_offer(&path, "tc_none", &["open"], "dismissed", json!({})).unwrap());
        assert_eq!(offer_state(&read(), "tc_none"), OfferState::Missing);
    }

    #[test]
    fn not_now_and_change_never_both_win() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings-offers.json");
        let open = |tc: &str| {
            edit_offer(&path, tc, |e| {
                *e = json!({"ts": "2026-12-22T10:00:00Z", "state": "open",
                    "changes": [{"setting": "your_name", "value": "Todd"}]});
            })
            .unwrap()
        };
        open("tc_race");
        // Change is applying (it holds the guard): Not Now is refused and the card stays.
        let change = Applying::start("conv_race/tc_race".into()).unwrap();
        let refused = dismiss_offer(&path, "conv_race/tc_race".into(), "tc_race").unwrap_err();
        assert_eq!(refused.0, 409);
        assert!(matches!(
            offer_state(&read_offers(&path), "tc_race"),
            OfferState::Open { .. }
        ));
        drop(change);
        // Change finished first: Not Now can't overwrite it.
        assert!(move_offer(&path, "tc_race", &["open"], "applied", json!({})).unwrap());
        assert_eq!(
            dismiss_offer(&path, "conv_race/tc_race".into(), "tc_race")
                .unwrap_err()
                .1,
            "These settings were changed already."
        );
        assert_eq!(
            offer_state(&read_offers(&path), "tc_race"),
            OfferState::Applied
        );
        // Not Now first: Change finds it put away; a second Not Now is a no-op.
        open("tc_later");
        assert!(dismiss_offer(&path, "conv_race/tc_later".into(), "tc_later").unwrap());
        assert!(!dismiss_offer(&path, "conv_race/tc_later".into(), "tc_later").unwrap());
        assert!(!move_offer(&path, "tc_later", &["open"], "applying", json!({})).unwrap());
        assert_eq!(
            offer_state(&read_offers(&path), "tc_later"),
            OfferState::Dismissed
        );
        // A card a tap left busy (nothing is applying it now) can still be put away.
        open("tc_orphan");
        assert!(move_offer(&path, "tc_orphan", &["open"], "applying", json!({})).unwrap());
        assert!(dismiss_offer(&path, "conv_race/tc_orphan".into(), "tc_orphan").unwrap());
        assert_eq!(
            offer_state(&read_offers(&path), "tc_orphan"),
            OfferState::Dismissed
        );
    }

    #[test]
    fn only_the_newest_offers_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings-offers.json");
        for i in 0..(KEEP_OFFERS + 5) {
            edit_offer(&path, &format!("tc_{i:04}"), |e| {
                *e = json!({"ts": format!("2026-12-22T10:{:02}:00Z", i), "state": "open"});
            })
            .unwrap();
        }
        let all = read_offers(&path);
        assert_eq!(all.len(), KEEP_OFFERS);
        assert!(
            !all.contains_key("tc_0000") && all.contains_key(&format!("tc_{:04}", KEEP_OFFERS + 4))
        );
    }

    #[test]
    fn an_offer_expires_after_a_day() {
        let now: jiff::Timestamp = "2026-12-22T12:00:00Z".parse().unwrap();
        assert!(!expired("2026-12-22T00:00:00Z", now));
        assert!(expired("2026-12-21T11:59:00Z", now));
        assert!(expired("not a time", now));
    }

    #[test]
    fn two_taps_at_once_apply_once() {
        let first = Applying::start("conv_a/tc_b".into()).unwrap();
        assert!(Applying::start("conv_a/tc_b".into()).is_none());
        assert!(Applying::start("conv_a/tc_c".into()).is_some());
        drop(first);
        assert!(Applying::start("conv_a/tc_b".into()).is_some());
    }

    #[test]
    fn the_change_tool_lists_only_safe_settings() {
        let spec = kip_change_settings_spec();
        let keys = &spec["function"]["parameters"]["properties"]["changes"]["items"]["properties"]
            ["setting"]["enum"];
        assert_eq!(
            keys,
            &json!([
                "default_model",
                "daily_limit",
                "extra_today",
                "default_coding_agent",
                "your_name"
            ])
        );
    }
}
