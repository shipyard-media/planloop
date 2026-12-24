//! The right model for one request (shipyard-media/kip#220).
//!
//! Code goes to the person's coding agent by itself. Changing code always did
//! ([`crate::workflow`]); this adds reading it ("look through my repos"), when the chat runs on
//! an ordinary model and a coding agent is ready on the person's own plan. The conversation
//! keeps its model: only this one reply comes from the agent, and when the agent can't take the
//! job the chat's own model answers as before.
//!
//! For the rest, Kip suggests a better model that is already set up, on the Switch card it has
//! for `kip.switch_model`: after the answer, only when the fit is clear, once per conversation,
//! and not again anywhere for a week when the person didn't take it.
//!
//! Neither asks a model anything extra: two more routes join the decision step
//! ([`crate::routes`]) when they could lead somewhere, and the word lists here cover the
//! messages that step isn't asked about.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::config::{self, Config, Resolved, WorkflowEnabled};
use crate::paths::Paths;
use crate::routes::Route;
use crate::settings;
use crate::tools::ModelChoice;

/// The trace event that says who answers instead of the conversation's model:
/// `{from, to, name}`, or `{state: "returned"}` when the chat's own model took over again.
pub const HANDOVER_EVENT: &str = "model.handover";

/// How long a coding agent that couldn't do a job is left alone in that conversation.
const REST_AFTER_FAILURE_SECS: i64 = 60 * 60;
/// How long a model the person didn't switch to isn't suggested anywhere.
const QUIET_SECS: i64 = 7 * 24 * 60 * 60;
const KEEP_SUGGESTIONS: usize = 50;

pub const READ_CODE: Route = Route {
    name: "read_code",
    description: "Read existing code and explain it, without changing it: get to know a repository, say how something in it works, review a change, find where something happens. Not a general question about programming.",
    examples: &[
        "Look through my repos and tell me how they fit together",
        "How does the login work in this project?",
        "Review the open pull request",
    ],
};

pub const HARD_THINKING: Route = Route {
    name: "hard_thinking",
    description: "Needs long, careful reasoning to get right: difficult math or a proof, a contract to check, a big decision that weighs many things. Not an ordinary question.",
    examples: &[
        "Prove that there are infinitely many primes of the form 4k+3",
        "Compare these two job offers over ten years, with taxes and stock",
    ],
};

/// What a request needs that the chat's model isn't best at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Code,
    Hard,
    Pictures,
}

impl Need {
    pub fn as_str(self) -> &'static str {
        match self {
            Need::Code => "code",
            Need::Hard => "hard",
            Need::Pictures => "pictures",
        }
    }

    pub fn of_route(name: &str) -> Option<Need> {
        if name == READ_CODE.name {
            Some(Need::Code)
        } else if name == HARD_THINKING.name {
            Some(Need::Hard)
        } else {
            None
        }
    }
}

/// How a message with this route starts: both routes here are answered in the chat.
pub fn start_route(name: &'static str) -> &'static str {
    match Need::of_route(name) {
        Some(_) => "chat",
        None => name,
    }
}

// Reading code, by its words.

/// Words that only mean code ("the codebase"). Not "code" itself: outside a project that is as
/// often a door's or a coupon's.
const CODE_PLACES: &[&str] = &[
    "codebase",
    "codebases",
    "repo",
    "repos",
    "repository",
    "repositories",
    "commit",
    "commits",
];
/// Words that mean code in a conversation that works in a project.
const PROJECT_PARTS: &[&str] = &[
    "project", "app", "site", "website", "service", "server", "backend", "frontend", "folder",
];
const POINTERS: &[&str] = &[
    "my", "our", "your", "this", "that", "the", "these", "those", "all", "both", "its", "their",
];
const READING: &[&str] = &[
    "look",
    "looks",
    "read",
    "review",
    "explain",
    "understand",
    "know",
    "learn",
    "study",
    "analyze",
    "analyse",
    "audit",
    "summarize",
    "summarise",
    "describe",
    "walk",
    "trace",
    "compare",
    "inspect",
    "explore",
    "examine",
    "check",
    "dig",
    "through",
    "why",
    "where",
    "works",
    "work",
    "does",
    "do",
    "structure",
    "structured",
    "architecture",
    "organized",
    "familiar",
    "overview",
    "about",
];
/// What a follow-up points back with ("where does it save that?").
const BACK: &[&str] = &[
    "it", "its", "that", "this", "there", "they", "them", "those", "these", "one", "ones",
];

fn words(content: &str) -> Vec<String> {
    content
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '\u{2019}'))
        .map(|w| w.trim_matches(['\'', '\u{2019}']).to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Whether a message asks to read code that is there. `in_project`: the conversation works in
/// an existing project. `after_code`: the reply before it came from the coding agent.
pub fn reads_code(content: &str, in_project: bool, after_code: bool) -> bool {
    if crate::workflow::asks_for_reminder(content) {
        return false;
    }
    let words = words(content);
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let how = words
        .iter()
        .zip(words.iter().skip(1))
        .any(|(a, b)| a == "how" && b != "many" && b != "much");
    if !has(READING) && !how {
        return false;
    }
    if crate::artifact::names_source_file(content) || content.contains("github.com/") {
        return true;
    }
    // "my three repos", never "a repository" or "the repository pattern".
    let pointed = |list: &[&str]| {
        words.iter().enumerate().any(|(i, w)| {
            list.contains(&w.as_str())
                && words.get(i + 1).is_none_or(|next| next != "pattern")
                && words[i.saturating_sub(3)..i]
                    .iter()
                    .any(|p| POINTERS.contains(&p.as_str()))
        })
    };
    let lower = content.to_lowercase();
    if pointed(CODE_PLACES) || lower.contains("pull request") || lower.contains("source code") {
        return true;
    }
    if in_project && (pointed(PROJECT_PARTS) || crate::workflow::names_code(&words)) {
        return true;
    }
    // "And where does it save that?" right after the agent explained something.
    after_code && words.len() <= 25 && content.contains('?') && has(BACK)
}

// Who takes the job.

/// The coding agent that reads code for a conversation on `chat`, as an alias
/// (`agent/claude`), or None when the chat's model should do it itself:
/// - it already is a coding agent, or it runs on this Mac, where the words stay until the
///   person says otherwise,
/// - no agent is signed in on the person's own plan. A model that charges by use never takes a
///   job by itself, and neither does an agent somebody else signed in to.
pub fn agent_for(cfg: &Config, chat: &Resolved, agents: &[String], shared: bool) -> Option<String> {
    if chat.subscription_agent.is_some()
        || is_local(chat)
        || shared
        || cfg.workflows.coding.enabled == WorkflowEnabled::Never
    {
        return None;
    }
    let ready = |alias: &str| {
        !cfg.models.aliases.contains_key(alias)
            && config::parse_subscription_model_alias(alias)
                .is_some_and(|(agent, _)| agents.iter().any(|a| a == agent))
    };
    let chosen = &cfg.workflows.coding.roles.coder;
    if !chosen.is_empty() {
        return chosen.iter().find(|a| ready(a)).cloned();
    }
    crate::workflow::agent_coder_order(cfg)
        .into_iter()
        .find(|a| ready(a))
}

/// A name people know: "Claude Code" for `agent/claude`.
pub fn agent_name(alias: &str) -> String {
    match config::parse_subscription_model_alias(alias) {
        Some((agent, _)) => crate::tools::agent_display_name(agent),
        None => alias.to_string(),
    }
}

fn is_local(m: &Resolved) -> bool {
    m.egress.is_none() && m.subscription_agent.is_none()
}

/// The last handed-over run in a trace, and whether the agent answered. None when there was
/// none.
fn last_handover(trace: &[Value]) -> Option<(&str, bool, i64)> {
    let ev = trace.iter().rev().find(|e| e["type"] == HANDOVER_EVENT)?;
    let run = ev["run"].as_str()?;
    let answered = ev["state"] != "returned"
        && trace
            .iter()
            .rev()
            .find(|e| e["type"] == "run.end" && e["run"] == run)
            .is_none_or(|e| e["status"] != "error");
    Some((run, answered, seconds(&ev["ts"])?))
}

fn seconds(ts: &Value) -> Option<i64> {
    ts.as_str()?
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_second())
}

/// The coding agent failed in this conversation a moment ago (its plan's limit, or it couldn't
/// be reached), so the chat's own model answers rather than waiting for it again.
pub fn agent_rests(trace: &[Value], now: i64) -> bool {
    last_handover(trace).is_some_and(|(_, ok, at)| !ok && now - at < REST_AFTER_FAILURE_SECS)
}

/// The reply before `run` came from the coding agent.
pub fn after_code(trace: &[Value], run: &str) -> bool {
    let before = trace
        .iter()
        .rev()
        .find(|e| e["type"] == "run.start" && e["run"] != run)
        .and_then(|e| e["run"].as_str());
    last_handover(trace).is_some_and(|(id, ok, _)| ok && before == Some(id))
}

/// A run started by a schedule: nobody is there for a card, and it keeps the model it was set
/// up with.
pub fn is_scheduled(trace: &[Value], run: &str) -> bool {
    trace
        .iter()
        .rev()
        .any(|e| e["run"] == run && e["type"] == "message" && e["scheduled"].is_string())
}

// What to suggest.

/// How good a model is at hard questions, as far as its name says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strength {
    Light,
    Strong,
    /// Nothing is claimed about it: never suggested, and never suggested away from.
    Unknown,
}

/// The billions of parameters a name gives: 14 for "qwen3:14b".
fn size(name: &str) -> Option<f32> {
    name.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .find_map(|p| p.strip_suffix('b')?.parse().ok())
}

pub fn strength(name: &str) -> Strength {
    let lower = name.to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .filter(|p| !p.is_empty())
        .collect();
    if parts.iter().any(|p| {
        matches!(
            *p,
            "haiku" | "mini" | "nano" | "flash" | "lite" | "fast" | "small" | "tiny" | "instant"
        )
    }) || size(&lower).is_some_and(|b| b <= 34.0)
    {
        return Strength::Light;
    }
    let version_after = |family: &str| {
        parts.iter().enumerate().find_map(|(i, p)| {
            (*p == family)
                .then(|| parts.get(i + 1)?.parse::<f32>().ok())
                .flatten()
        })
    };
    let has = |w: &str| parts.contains(&w);
    if has("opus")
        || has("sonnet")
        || has("fable")
        || version_after("gpt").is_some_and(|v| v >= 5.0)
        || version_after("grok").is_some_and(|v| v >= 4.0)
        || (has("gemini") && has("pro"))
    {
        return Strength::Strong;
    }
    Strength::Unknown
}

fn chat_strength(chat: &Resolved) -> Strength {
    match (&chat.subscription_agent, &chat.subscription_model) {
        (Some(_), None) => Strength::Strong,
        (Some(_), Some(m)) => strength(m),
        (None, _) if is_local(chat) => match strength(&chat.model) {
            // What fits on most Macs is small, unless its name says otherwise.
            Strength::Unknown if size(&chat.model.to_ascii_lowercase()).is_none() => {
                Strength::Light
            }
            s => s,
        },
        _ => strength(&chat.model),
    }
}

fn sees_pictures(chat: &Resolved) -> bool {
    match chat.subscription_agent.as_deref() {
        Some(agent) => plan_sees_pictures(agent),
        None => chat.vision,
    }
}

/// The agents that get a message's pictures (`run_subscription_agent_turn`).
fn plan_sees_pictures(agent: &str) -> bool {
    matches!(agent, "claude" | "agy")
}

/// Whether a model better at `need` than the chat's could be worth a card at all, before
/// looking for one.
pub fn could_do_better(need: Need, chat: &Resolved) -> bool {
    match need {
        Need::Pictures => !sees_pictures(chat),
        Need::Hard => chat_strength(chat) == Strength::Light,
        Need::Code => {
            chat.subscription_agent.is_none()
                && (is_local(chat) || chat_strength(chat) == Strength::Light)
        }
    }
}

/// A model on the Switch card, and what the person should know before switching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub model: ModelChoice,
    pub need: Need,
    /// It runs on a plan the person has, so a message costs nothing extra.
    pub plan: bool,
    /// It charges by use, and more than the chat's model does.
    pub costs_more: bool,
    /// The chat's model runs on this Mac and this one doesn't.
    pub goes_online: bool,
}

impl Suggestion {
    /// The fields of its `model.offer`.
    pub fn json(&self, tc: &str) -> Value {
        json!({
            "tc": tc,
            "alias": self.model.alias,
            "name": self.model.name,
            "provider": self.model.provider,
            "suggested": true,
            "why": self.need.as_str(),
            "on_plan": self.plan,
            "costs_more": self.costs_more,
            "goes_online": self.goes_online,
        })
    }
}

/// The model to suggest for `need`, or None when nothing set up is clearly better. `plans` are
/// the default models of the agents the person signed in to themselves, the preferred agent
/// first: those come before a model that charges by use, and a chat that is on a plan is only
/// ever moved to another one.
pub fn better_choice(
    cfg: &Config,
    need: Need,
    chat: &Resolved,
    choices: &[ModelChoice],
    plans: &[String],
) -> Option<Suggestion> {
    if !could_do_better(need, chat) {
        return None;
    }
    let make = |model: &ModelChoice, plan: bool| Suggestion {
        model: model.clone(),
        need,
        plan,
        costs_more: !plan,
        goes_online: is_local(chat),
    };
    let on_plan = plans
        .iter()
        .filter(|p| **p != chat.alias)
        .filter(|p| match config::parse_subscription_model_alias(p) {
            Some((agent, model)) => match need {
                Need::Pictures => plan_sees_pictures(agent),
                Need::Code => true,
                // Antigravity's own default is its light one.
                Need::Hard => {
                    agent != "agy" && model.is_none_or(|m| strength(m) != Strength::Light)
                }
            },
            None => false,
        })
        .find_map(|p| choices.iter().find(|c| c.alias == *p));
    if let Some(m) = on_plan {
        return Some(make(m, true));
    }
    if chat.subscription_agent.is_some() {
        return None;
    }
    choices
        .iter()
        .filter(|c| c.alias != chat.alias)
        .find(|c| {
            let synth;
            let a = match cfg.models.aliases.get(&c.alias) {
                Some(a) => a,
                None => match config::parse_discovered_alias(&c.alias) {
                    Some((provider, model)) => {
                        synth = config::Alias::discovered(provider, model);
                        &synth
                    }
                    None => return false,
                },
            };
            a.egress_provider().is_some()
                && strength(&a.model) == Strength::Strong
                && (need != Need::Pictures || a.sees_images())
        })
        .map(|m| make(m, false))
}

// Staying quiet.

/// A conversation that already had a Switch card, asked for or not.
pub fn had_card(trace: &[Value]) -> bool {
    trace.iter().any(|e| e["type"] == "model.offer")
}

fn suggestions_path(paths: &Paths) -> PathBuf {
    paths.home.join("model-suggestions.json")
}

fn read_suggestions(paths: &Paths) -> Vec<Value> {
    std::fs::read(suggestions_path(paths))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The person saw this model suggested in the last week and didn't switch: Not Now, or no
/// answer, is a no everywhere for that long.
pub fn is_quiet(paths: &Paths, alias: &str, now: i64) -> bool {
    read_suggestions(paths).iter().any(|s| {
        s["alias"] == alias
            && seconds(&s["ts"]).is_some_and(|at| now - at < QUIET_SECS)
            && s["conv"]
                .as_str()
                .is_none_or(|c| settings::stored_conv_alias(paths, c).as_deref() != Some(alias))
    })
}

pub fn remember(paths: &Paths, conv: &str, tc: &str, alias: &str, ts: &str) -> Result<(), String> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_suggestions(paths);
    all.push(json!({"conv": conv, "tc": tc, "alias": alias, "ts": ts}));
    save(paths, &all)
}

/// Not Now on card `tc`. False when it isn't a card kept here, or was put away already.
pub fn put_away(paths: &Paths, conv: &str, tc: &str) -> Result<bool, String> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_suggestions(paths);
    let Some(s) = all
        .iter_mut()
        .find(|s| s["conv"] == conv && s["tc"] == tc && s["dismissed"] != true)
    else {
        return Ok(false);
    };
    s["dismissed"] = json!(true);
    save(paths, &all).map(|()| true)
}

/// The suggestion a conversation still shows when it's opened again: the one under its last
/// answer, until the person switches, says Not Now or writes on.
pub fn open_card(paths: &Paths, conv: &str, trace: &[Value]) -> Option<Value> {
    let last = trace.iter().rev().find(|e| e["type"] == "run.start")?;
    let offer = trace
        .iter()
        .rev()
        .find(|e| e["type"] == "model.offer" && e["suggested"] == true)
        .filter(|e| e["run"] == last["run"])?;
    let waiting = read_suggestions(paths)
        .iter()
        .any(|s| s["conv"] == conv && s["tc"] == offer["tc"] && s["dismissed"] != true)
        && settings::stored_conv_alias(paths, conv).as_deref() != offer["alias"].as_str();
    waiting.then(|| offer.clone())
}

static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn save(paths: &Paths, all: &[Value]) -> Result<(), String> {
    let from = all.len().saturating_sub(KEEP_SUGGESTIONS);
    let bytes = serde_json::to_vec_pretty(&all[from..]).map_err(|e| e.to_string())?;
    let path = suggestions_path(paths);
    crate::util::atomic_write(&path, &bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(extra: &str) -> Config {
        serde_yaml_ng::from_str(&format!(
            "models:\n  default: cheap\n  aliases:\n    cheap: {{ via: exeat, provider: openrouter, model: deepseek/deepseek-v4.1-flash }}\n    middle: {{ via: exeat, provider: openrouter, model: z-ai/glm-5.3 }}\n    small: {{ base_url: \"http://127.0.0.1:11434/v1\", model: \"qwen3:14b\" }}\n    opus: {{ via: exeat, provider: anthropic, model: claude-opus-4-5 }}\n{extra}"
        ))
        .unwrap()
    }

    fn chat(cfg: &Config, alias: &str) -> Resolved {
        let all = ["openrouter", "anthropic"].map(String::from);
        let agents = ["claude", "codex", "agy"].map(String::from);
        cfg.resolve_with_agents(Some(alias), &all, &agents)
            .unwrap()
            .remove(0)
    }

    fn choice(alias: &str) -> ModelChoice {
        ModelChoice {
            alias: alias.into(),
            name: alias.into(),
            provider: "P".into(),
        }
    }

    fn choices() -> Vec<ModelChoice> {
        [
            "cheap",
            "middle",
            "small",
            "opus",
            "agent/claude/claude-opus-5-5",
            "agent/claude/claude-haiku-5-5",
        ]
        .map(choice)
        .to_vec()
    }

    #[test]
    fn reading_code_is_recognized_by_its_words() {
        for yes in [
            "Look through my three repos and get to know them",
            "Can you go look at my repos on GitHub and tell me what they do?",
            "Explain the codebase to me",
            "Review the open pull request",
            "Why does src/parser.rs panic on empty input?",
            "Have a look at https://github.com/example/thing",
            "How is our repository organized?",
        ] {
            assert!(reads_code(yes, false, false), "{yes}");
        }
        for no in [
            "What is a repository?",
            "Explain the repository pattern",
            "How many repos do I have?",
            "What's a good tip on $240?",
            "Do I need the code to get in the gate?",
            "Explain how tides work",
            "Tell me about my week",
            "How does this app make money?",
            "Remind me to look through my repo tomorrow",
            "Read this contract for me",
            "",
        ] {
            assert!(!reads_code(no, false, false), "{no}");
        }
        // In a project, its parts are code too.
        assert!(reads_code(
            "How does the login work in this app?",
            true,
            false
        ));
        assert!(reads_code("Where are errors handled?", true, false));
        assert!(!reads_code("Draft an email to Sam for Friday", true, false));
        // A follow-up to the agent's answer stays with it; thanks doesn't.
        assert!(reads_code("And where does it save that?", false, true));
        assert!(!reads_code("And where does it save that?", false, false));
        assert!(!reads_code("Thanks, that's great", false, true));
    }

    #[test]
    fn only_a_ready_agent_on_the_persons_own_plan_takes_code() {
        let c = cfg("");
        let both = ["codex", "claude"].map(String::from);
        let takes = |c: &Config, alias: &str, agents: &[String], shared: bool| {
            agent_for(c, &chat(c, alias), agents, shared)
        };
        assert_eq!(
            takes(&c, "cheap", &both, false).as_deref(),
            Some("agent/claude")
        );
        assert_eq!(
            takes(&c, "opus", &both, false).as_deref(),
            Some("agent/claude")
        );
        assert_eq!(takes(&c, "cheap", &[], false), None, "none signed in");
        assert_eq!(takes(&c, "agent/codex", &both, false), None, "already one");
        assert_eq!(takes(&c, "small", &both, false), None, "stays on this Mac");
        assert_eq!(
            takes(&c, "cheap", &both, true),
            None,
            "somebody else's sign-in"
        );
        // The person's own default agent leads.
        let codex = cfg("exeat: { default_agent: codex }\n");
        assert_eq!(
            takes(&codex, "cheap", &both, false).as_deref(),
            Some("agent/codex")
        );
        // Coders the person listed are the only ones, and a paid one never takes over.
        let listed = cfg("workflows: { coding: { roles: { coder: [opus] } } }\n");
        assert_eq!(takes(&listed, "cheap", &both, false), None);
        let off = cfg("workflows: { coding: { enabled: never } }\n");
        assert_eq!(takes(&off, "cheap", &both, false), None);
    }

    #[test]
    fn a_name_says_how_strong_a_model_is_or_nothing() {
        for (name, want) in [
            ("claude-haiku-5-5", Strength::Light),
            ("deepseek/deepseek-v4.1-flash", Strength::Light),
            ("gpt-5-mini", Strength::Light),
            ("grok-4-fast", Strength::Light),
            ("qwen3:14b", Strength::Light),
            ("claude-opus-5-5", Strength::Strong),
            ("anthropic/claude-sonnet-4.5", Strength::Strong),
            ("openai/gpt-5.2", Strength::Strong),
            ("google/gemini-2.5-pro", Strength::Strong),
            ("x-ai/grok-4", Strength::Strong),
            ("gpt-4.1", Strength::Unknown),
            ("grok-3", Strength::Unknown),
            ("z-ai/glm-5.3", Strength::Unknown),
            ("llama-3.3-70b-versatile", Strength::Unknown),
        ] {
            assert_eq!(strength(name), want, "{name}");
        }
    }

    #[test]
    fn a_plan_is_suggested_before_a_model_that_costs_more() {
        let c = cfg("");
        let plan = ["agent/claude/claude-opus-5-5".to_string()];
        let best = |need, alias: &str, plans: &[String]| {
            better_choice(&c, need, &chat(&c, alias), &choices(), plans)
        };
        let s = best(Need::Hard, "cheap", &plan).unwrap();
        assert_eq!(s.model.alias, "agent/claude/claude-opus-5-5");
        assert!(s.plan && !s.costs_more && !s.goes_online);
        let s = best(Need::Hard, "cheap", &[]).unwrap();
        assert_eq!(s.model.alias, "opus");
        assert!(!s.plan && s.costs_more);
        // A chat on this Mac's own model is told that the other one is online.
        let s = best(Need::Code, "small", &plan).unwrap();
        assert!(s.plan && s.goes_online);
        // Not clearly better: nothing.
        assert_eq!(best(Need::Hard, "middle", &plan), None);
        assert_eq!(best(Need::Hard, "opus", &plan), None);
        assert_eq!(best(Need::Code, "agent/claude", &plan), None);
        // On a plan, never a model that charges.
        assert_eq!(best(Need::Hard, "agent/claude/claude-haiku-5-5", &[]), None);
        assert!(
            best(Need::Hard, "agent/claude/claude-haiku-5-5", &plan)
                .unwrap()
                .plan
        );
        // Pictures go to a model that sees them, and only from one that doesn't.
        assert_eq!(
            best(Need::Pictures, "middle", &[]).unwrap().model.alias,
            "opus"
        );
        assert_eq!(best(Need::Pictures, "opus", &plan), None);
        // Only what is set up.
        assert_eq!(
            better_choice(
                &c,
                Need::Hard,
                &chat(&c, "cheap"),
                &[choice("cheap")],
                &plan
            ),
            None
        );
    }

    #[test]
    fn a_model_the_person_did_not_take_stays_quiet_for_a_week() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: dir.path().to_path_buf(),
            socket: dir.path().join("s"),
            cache_dir: dir.path().join("cache"),
        };
        let ts = "2026-12-24T10:00:00Z";
        let at = seconds(&json!(ts)).unwrap();
        assert!(!is_quiet(&paths, "opus", at));
        remember(&paths, "conv_1", "tc_1", "opus", ts).unwrap();
        assert!(is_quiet(&paths, "opus", at + 60));
        assert!(!is_quiet(&paths, "other", at + 60));
        assert!(!is_quiet(&paths, "opus", at + QUIET_SECS));
        assert!(put_away(&paths, "conv_1", "tc_1").unwrap());
        assert!(!put_away(&paths, "conv_1", "tc_1").unwrap(), "once");
        assert!(is_quiet(&paths, "opus", at + 60));
        // Switched: it was welcome.
        std::fs::create_dir_all(paths.conv_dir("conv_1")).unwrap();
        settings::set_conv_alias(&paths, "conv_1", Some("opus")).unwrap();
        assert!(!is_quiet(&paths, "opus", at + 60));
    }

    #[test]
    fn an_agent_that_failed_here_rests_for_an_hour() {
        let ev = |ty: &str, run: &str, more: Value| {
            let mut e = json!({"type": ty, "run": run, "ts": "2026-12-24T10:00:00Z"});
            for (k, v) in more.as_object().unwrap() {
                e[k] = v.clone();
            }
            e
        };
        let now = seconds(&json!("2026-12-24T10:01:00Z")).unwrap();
        let mut t = vec![
            ev("run.start", "r1", json!({})),
            ev(HANDOVER_EVENT, "r1", json!({"to": "agent/claude"})),
            ev("run.end", "r1", json!({"status": "success"})),
            ev("run.start", "r2", json!({})),
        ];
        assert!(!agent_rests(&t, now));
        assert!(after_code(&t, "r2"));
        t.push(ev(HANDOVER_EVENT, "r2", json!({"to": "agent/claude"})));
        t.push(ev(HANDOVER_EVENT, "r2", json!({"state": "returned"})));
        t.push(ev("run.end", "r2", json!({"status": "success"})));
        t.push(ev("run.start", "r3", json!({})));
        assert!(agent_rests(&t, now));
        assert!(!after_code(&t, "r3"));
        assert!(!agent_rests(&t, now + REST_AFTER_FAILURE_SECS));
    }
}
