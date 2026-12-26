//! The right model for one request (shipyard-media/kip#220).
//!
//! Work that a coding agent on the person's own plan does clearly better goes to it by itself:
//! reading code (changing it always did, [`crate::workflow`]), long or hard work when the
//! chat's model isn't known to be strong at it, and photos the chat's model can't see. Only
//! that one reply comes from the plan. The conversation keeps its model, which also answers
//! when the plan can't (its limit, a sign-in that ended). Quick questions stay where they are.
//!
//! A switch that would cost money, or take a chat that stays on this Mac online, is never made
//! by itself: Kip suggests it on the Switch card it has for `kip.switch_model`, after the
//! answer, once per conversation, and not again anywhere for a week when it isn't taken.
//!
//! A small model judges what a message needs: the decision step ([`crate::routes`]) with two
//! more routes when that runs anyway, else the same kind of short question on its own. Nobody
//! is asked when the answer could change nothing, or when the words already say it.
//!
//! A model the person picked for a conversation, or for a message, is left alone, but for
//! photos it can't see.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::{self, Config, Resolved, WorkflowEnabled};
use crate::paths::Paths;
use crate::routes::Route;
use crate::settings;
use crate::tools::ModelChoice;
use crate::util::one_line;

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
    description: "Read code that already exists and explain it, without changing it: get to know a repository or a folder of source files, say how something in it works, review a change, find where something happens. Not a general question about programming.",
    examples: &[
        "Look through my repos and tell me how they fit together",
        "Read every file here and tell me what this program does",
        "How does the login work in this project?",
        "Review the open pull request",
    ],
};

pub const HARD_WORK: Route = Route {
    name: "hard_work",
    description: "Long or hard work that a quick answer gets wrong: difficult math or a proof, a contract to check line by line, a big decision that weighs many things, research across many sources, a long and careful piece of writing. Not an ordinary question, a short text or a list.",
    examples: &[
        "Prove that there are infinitely many primes of the form 4k+3",
        "Compare these two job offers over ten years, with taxes and stock",
        "Research the five best heat pumps for a cold climate and write me a full comparison",
    ],
};

/// Everything else, for a message whose starting route nobody has to pick.
const ORDINARY: Route = Route {
    name: "chat",
    description: "Everything else: small talk, a quick question, advice, a short text, a list, a summary, a reminder, or changing something small.",
    examples: &[
        "Thanks, that helps",
        "What's a good tip on $240?",
        "What is a closure in JavaScript?",
        "Write a birthday text for my sister",
        "Make the title on my page green",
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

    /// The need a handover was for. One that doesn't say was for code.
    pub(crate) fn of_handover(why: &Value) -> Need {
        match why.as_str() {
            Some("hard") => Need::Hard,
            Some("pictures") => Need::Pictures,
            _ => Need::Code,
        }
    }

    pub fn of_route(name: &str) -> Option<Need> {
        if name == READ_CODE.name {
            Some(Need::Code)
        } else if name == HARD_WORK.name {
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

/// Whether a message plainly asks to read code that is there. `code_here`: the conversation
/// works in a project, or its own folder holds source files. `after_code`: the reply before it
/// read code on the plan; that guess is only for when no model could judge the message.
pub fn reads_code(content: &str, code_here: bool, after_code: bool) -> bool {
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
    if pointed(CODE_PLACES)
        || ["pull request", "source code", "source file"]
            .iter()
            .any(|w| lower.contains(w))
    {
        return true;
    }
    if code_here && (pointed(PROJECT_PARTS) || crate::workflow::names_code(&words)) {
        return true;
    }
    // "And where does it save that?" right after the agent explained something.
    after_code && words.len() <= 25 && content.contains('?') && has(BACK)
}

/// The languages of source files, for [`has_code`]. Settings and data (JSON, YAML) and web
/// pages, which Kip makes itself, don't make a folder a codebase.
const SOURCE_FILES: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "swift", "java", "kt", "rb", "php",
    "c", "h", "cc", "cpp", "hpp", "cs", "m", "mm", "scala", "ex", "exs", "lua", "dart", "vue",
    "svelte", "sh", "sql", "r", "zig", "hs", "clj", "pl", "ipynb",
];
/// Folders with other people's code.
const NOT_THEIRS: &[&str] = &["node_modules", "vendor", "target", "dist", "build", "venv"];

/// Whether a folder holds source files, a few levels down. Looks at a bounded number of names.
pub fn has_code(dir: &Path) -> bool {
    let mut left = 2000;
    let mut level = vec![dir.to_path_buf()];
    for _ in 0..4 {
        let mut next = Vec::new();
        for entry in level
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .flatten()
        {
            left -= 1;
            if left == 0 {
                return false;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if kind.is_file() && is_source_file(&name) {
                return true;
            }
            if kind.is_dir() && !NOT_THEIRS.contains(&name.as_str()) {
                next.push(entry.path());
            }
        }
        level = next;
    }
    false
}

pub fn is_source_file(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| SOURCE_FILES.contains(&ext.to_ascii_lowercase().as_str()))
}

/// The message brings the code along, or says where it is online.
pub fn brings_code(content: &str) -> bool {
    content.contains("```")
        || ["github.com/", "gitlab.com/", "bitbucket.org/"]
            .iter()
            .any(|h| content.contains(h))
        || content
            .lines()
            .filter(|l| l.trim_end().ends_with(['{', '}', ';', ')', ':']))
            .count()
            >= 3
}

/// Told to the model that answers a request about code when there is none to read.
pub const NO_CODE_NOTE: &str = "(From Kip, not from the person: this sounds like a request about code that already exists, but none is within reach. This chat's folder has no source files, and GitHub isn't connected. If the code isn't in the conversation itself, don't guess at it, don't go looking in other places, and don't describe code you haven't read. Say in one sentence that you can't see it yet, and ask which code they mean and how they'd like to bring it: connect GitHub in Settings \u{203a} Connections, or attach the files here. If the message isn't about existing code after all, just answer it.)";

// What a small model is asked.

/// The reply before this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Before {
    /// What the person had asked.
    pub asked: String,
    /// What it needed, when it was answered on the plan.
    pub need: Option<Need>,
}

/// The message before `run`, thanks and the like aside, and whether the plan answered it.
pub fn before(trace: &[Value], run: &str) -> Option<Before> {
    let (last, asked) = trace
        .iter()
        .rev()
        .filter(|e| e["type"] == "message" && e["role"] == "user" && e["run"] != run)
        .filter_map(|e| Some((e["run"].as_str()?, e["content"].as_str()?)))
        .find(|(_, asked)| !crate::workflow::only_small_talk(asked))?;
    Some(Before {
        asked: asked.to_string(),
        need: handover(trace, last).filter(|h| h.answered).map(|h| h.need),
    })
}

/// The routes for a question about nothing but the need.
pub fn routes(needs: &[Need]) -> Vec<Route> {
    let mut all = vec![ORDINARY];
    all.extend(extra_routes(needs));
    all
}

/// The routes that join the decision step.
pub fn extra_routes(needs: &[Need]) -> Vec<Route> {
    [(Need::Code, READ_CODE), (Need::Hard, HARD_WORK)]
        .into_iter()
        .filter(|(n, _)| needs.contains(n))
        .map(|(_, r)| r)
        .collect()
}

/// What the small model should know about the message before, so that "and the second one?" is
/// understood: one line, or nothing.
pub fn about_before(before: Option<&Before>) -> String {
    let Some(b) = before else {
        return String::new();
    };
    let cut = one_line(&b.asked, 200);
    match b.need {
        Some(Need::Code) => format!("The message before it was {}: {cut}\n", READ_CODE.name),
        Some(Need::Hard) => format!("The message before it was {}: {cut}\n", HARD_WORK.name),
        _ => format!("The message before it was: {cut}\n"),
    }
}

/// The question for [`routes`].
pub fn question(content: &str, code_here: bool, before: Option<&Before>) -> String {
    let cut: String = content.chars().take(1500).collect();
    format!(
        "This chat's folder {}.\n{}Message: {cut}",
        if code_here {
            "has source code in it"
        } else {
            "has no code in it"
        },
        about_before(before)
    )
}

/// "Go on", or a yes to what the last reply offered: the same work continues.
pub fn carries_on(content: &str) -> bool {
    let words = words(content);
    let said = words.join(" ");
    words.len() <= 4
        && [
            "yes",
            "yeah",
            "yep",
            "sure",
            "please do",
            "go on",
            "go ahead",
            "continue",
            "keep going",
            "carry on",
            "do it",
            "do that",
        ]
        .iter()
        .any(|w| said == *w || said.starts_with(&format!("{w} ")))
}

/// The need to go by. A few words on their own are never hard work, whatever a small model
/// says: a quick question that stays is a smaller mistake than one that uses up the plan.
pub fn settled(need: Option<Need>, content: &str, before: Option<&Before>) -> Option<Need> {
    let goes_on = before.is_some_and(|b| b.need == Some(Need::Hard));
    need.filter(|n| *n != Need::Hard || goes_on || words(content).len() >= 5)
}

// Who takes the job.

/// Whether the plan `alias` runs on is clearly good at `need`.
pub(crate) fn plan_suits(need: Need, alias: &str) -> bool {
    match config::parse_subscription_model_alias(alias) {
        Some((agent, model)) => match need {
            Need::Pictures => plan_sees_pictures(agent),
            Need::Code => true,
            // Antigravity's own default is its light one.
            Need::Hard => agent != "agy" && model.is_none_or(|m| strength(m) != Strength::Light),
        },
        None => false,
    }
}

/// The agent that takes a message that needs `need` from a conversation on `chat`, as an alias
/// (`agent/claude`), or None when the chat's model should do it itself:
/// - it already is a coding agent, or it runs on this Mac, where the words stay until the
///   person says otherwise,
/// - it is as good at it, as far as its name says,
/// - the person has no plan that suits. `plans` are theirs alone, the preferred one first, each
///   with the model it runs by default. A model that charges by use never takes a job by itself.
pub fn taker(cfg: &Config, need: Need, chat: &Resolved, plans: &[String]) -> Option<String> {
    if chat.subscription_agent.is_some() || is_local(chat) {
        return None;
    }
    let better = match need {
        Need::Code => cfg.workflows.coding.enabled != WorkflowEnabled::Never,
        Need::Hard => chat_strength(chat) != Strength::Strong,
        Need::Pictures => !sees_pictures(chat),
    };
    if !better {
        return None;
    }
    let suited = plans
        .iter()
        .filter(|p| plan_suits(need, p))
        .filter_map(|p| config::parse_subscription_model_alias(p).map(|(agent, _)| agent))
        .collect::<Vec<_>>();
    let chosen = &cfg.workflows.coding.roles.coder;
    if need == Need::Code && !chosen.is_empty() {
        return chosen
            .iter()
            .filter(|a| !cfg.models.aliases.contains_key(*a))
            .find(|a| {
                config::parse_subscription_model_alias(a).is_some_and(|(g, _)| suited.contains(&g))
            })
            .cloned();
    }
    suited
        .into_iter()
        .map(|agent| format!("agent/{agent}"))
        .find(|a| !cfg.models.aliases.contains_key(a))
}

/// Whether a card could be worth it: the model that would do better costs money, or takes a
/// chat that stays on this Mac online. With a plan that suits, nothing needs asking.
pub fn may_need_card(need: Need, chat: &Resolved, plans: &[String]) -> bool {
    could_do_better(need, chat)
        && (is_local(chat)
            || match need {
                Need::Pictures => !plans.iter().any(|p| plan_suits(need, p)),
                _ => plans.is_empty(),
            })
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

/// One reply that went to the plan.
struct Handover {
    need: Need,
    /// The agent answered, rather than giving the job back.
    answered: bool,
    at: i64,
}

/// How the handover of `run` went. None when it wasn't handed over.
fn handover(trace: &[Value], run: &str) -> Option<Handover> {
    let first = trace
        .iter()
        .find(|e| e["type"] == HANDOVER_EVENT && e["run"] == run && e["state"].is_null())?;
    let gave_up = trace.iter().any(|e| {
        e["run"] == run
            && (e["type"] == HANDOVER_EVENT && e["state"] == "returned"
                || e["type"] == "run.end" && e["status"] == "error")
    });
    Some(Handover {
        need: Need::of_handover(&first["why"]),
        answered: !gave_up,
        at: seconds(&first["ts"])?,
    })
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
    trace
        .iter()
        .rev()
        .find(|e| e["type"] == HANDOVER_EVENT)
        .and_then(|e| handover(trace, e["run"].as_str()?))
        .is_some_and(|h| !h.answered && now - h.at < REST_AFTER_FAILURE_SECS)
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
    // A chat on a plan stays on it.
    chat.subscription_agent.is_none()
        && match need {
            Need::Pictures => !sees_pictures(chat),
            Need::Hard => chat_strength(chat) == Strength::Light,
            Need::Code => is_local(chat) || chat_strength(chat) == Strength::Light,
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
/// the default models of the person's own plans, the preferred one first. Those come before a
/// model that charges by use, and only for a chat on this Mac: any other one goes to the plan
/// without asking ([`taker`]).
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
    if is_local(chat) {
        let on_plan = plans
            .iter()
            .filter(|p| plan_suits(need, p))
            .find_map(|p| choices.iter().find(|c| c.alias == *p));
        if let Some(m) = on_plan {
            return Some(make(m, true));
        }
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
            "Read every source file and tell me how it fits together.",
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
    fn the_persons_own_plan_takes_what_it_does_clearly_better() {
        let c = cfg("");
        let plans = ["agent/claude/claude-opus-5-5", "agent/codex"].map(String::from);
        let takes = |c: &Config, need, alias: &str, plans: &[String]| {
            taker(c, need, &chat(c, alias), plans)
        };
        let claude = Some("agent/claude".to_string());
        // Code from any model that charges by use, hard work only from one not known as strong.
        assert_eq!(takes(&c, Need::Code, "cheap", &plans), claude);
        assert_eq!(takes(&c, Need::Code, "opus", &plans), claude);
        assert_eq!(takes(&c, Need::Hard, "cheap", &plans), claude);
        assert_eq!(takes(&c, Need::Hard, "middle", &plans), claude);
        assert_eq!(takes(&c, Need::Hard, "opus", &plans), None);
        // Photos only from a model that can't see them, to one that can.
        assert_eq!(takes(&c, Need::Pictures, "cheap", &plans), claude);
        assert_eq!(takes(&c, Need::Pictures, "opus", &plans), None);
        assert_eq!(takes(&c, Need::Pictures, "cheap", &plans[1..]), None);
        // A plan that runs a light model is no better at hard work.
        let light = ["agent/claude/claude-haiku-5-5", "agent/agy"].map(String::from);
        assert_eq!(takes(&c, Need::Hard, "cheap", &light), None);
        assert_eq!(takes(&c, Need::Code, "cheap", &light), claude);
        for need in [Need::Code, Need::Hard, Need::Pictures] {
            assert_eq!(takes(&c, need, "cheap", &[]), None, "no plan");
            assert_eq!(takes(&c, need, "agent/codex", &plans), None, "on a plan");
            assert_eq!(takes(&c, need, "small", &plans), None, "stays on this Mac");
        }
        // Coders the person listed are the only ones, and a paid one never takes over.
        let codex = cfg("workflows: { coding: { roles: { coder: [opus, agent/codex] } } }\n");
        assert_eq!(
            takes(&codex, Need::Code, "cheap", &plans).as_deref(),
            Some("agent/codex")
        );
        let listed = cfg("workflows: { coding: { roles: { coder: [opus] } } }\n");
        assert_eq!(takes(&listed, Need::Code, "cheap", &plans), None);
        let off = cfg("workflows: { coding: { enabled: never } }\n");
        assert_eq!(takes(&off, Need::Code, "cheap", &plans), None);
        assert_eq!(takes(&off, Need::Hard, "cheap", &plans), claude);
    }

    #[test]
    fn a_card_is_only_for_a_switch_that_costs_or_goes_online() {
        let c = cfg("");
        let plan = ["agent/claude/claude-opus-5-5".to_string()];
        let card =
            |need, alias: &str, plans: &[String]| may_need_card(need, &chat(&c, alias), plans);
        for need in [Need::Code, Need::Hard, Need::Pictures] {
            assert!(!card(need, "cheap", &plan), "the plan takes it: {need:?}");
            assert!(card(need, "cheap", &[]), "a paid one could: {need:?}");
            assert!(card(need, "small", &plan), "goes online: {need:?}");
            assert!(
                !card(need, "agent/claude/claude-haiku-5-5", &plan),
                "{need:?}"
            );
        }
        assert!(!card(Need::Hard, "middle", &[]), "not known to be light");
        // The only plan can't see photos, so a paid model may still be suggested.
        assert!(card(Need::Pictures, "cheap", &["agent/codex".to_string()]));
    }

    #[test]
    fn a_folder_with_source_files_holds_code() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::write(d.join("receipt.pdf"), "").unwrap();
        std::fs::write(d.join("index.html"), "").unwrap();
        std::fs::create_dir_all(d.join("node_modules/x")).unwrap();
        std::fs::write(d.join("node_modules/x/a.js"), "").unwrap();
        std::fs::create_dir_all(d.join(".git/hooks")).unwrap();
        std::fs::write(d.join(".git/hooks/a.sh"), "").unwrap();
        assert!(!has_code(d), "a page Kip made and a PDF are no codebase");
        std::fs::create_dir_all(d.join("shop/src/util")).unwrap();
        std::fs::write(d.join("shop/src/util/money.PY"), "").unwrap();
        assert!(has_code(d));
        assert!(brings_code("What does this do?\n```\nlet x = 1\n```"));
        assert!(brings_code("Look at https://github.com/example/thing"));
        assert!(!brings_code("Get to know my repos"));
    }

    #[test]
    fn the_small_model_is_told_what_came_before() {
        let q = question("And the second one?", false, None);
        assert_eq!(
            q,
            "This chat's folder has no code in it.\nMessage: And the second one?"
        );
        let before = Before {
            asked: "Look through my repos".into(),
            need: Some(Need::Code),
        };
        let q = question("And the second one?", true, Some(&before));
        assert!(q.contains("has source code in it"), "{q}");
        assert!(
            q.contains("before it was read_code: Look through my repos\n"),
            "{q}"
        );
        let names = |needs: &[Need]| crate::routes::names(&routes(needs));
        assert_eq!(
            names(&[Need::Code, Need::Hard]),
            ["chat", "read_code", "hard_work"]
        );
        assert_eq!(names(&[Need::Hard]), ["chat", "hard_work"]);
        let hard = |text, before| settled(Some(Need::Hard), text, before);
        assert_eq!(hard("Capital of Peru?", None), None);
        assert_eq!(
            hard("Prove there are infinitely many primes", None),
            Some(Need::Hard)
        );
        let b = Before {
            asked: "Buy or rent?".into(),
            need: Some(Need::Hard),
        };
        assert_eq!(hard("And over twenty?", Some(&b)), Some(Need::Hard));
        for yes in ["Yes", "go on", "Yes please", "sure, do it", "Keep going!"] {
            assert!(carries_on(yes), "{yes}");
        }
        for no in [
            "Thanks!",
            "ok",
            "yes but what about the weather today",
            "surely not",
        ] {
            assert!(!carries_on(no), "{no}");
        }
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
    fn what_is_suggested_says_what_it_costs() {
        let c = cfg("");
        let plan = ["agent/claude/claude-opus-5-5".to_string()];
        let best = |need, alias: &str, plans: &[String]| {
            better_choice(&c, need, &chat(&c, alias), &choices(), plans)
        };
        let s = best(Need::Hard, "cheap", &[]).unwrap();
        assert_eq!(s.model.alias, "opus");
        assert!(!s.plan && s.costs_more && !s.goes_online);
        // A chat on this Mac's own model is told that the other one is online: the plan first.
        let s = best(Need::Code, "small", &plan).unwrap();
        assert_eq!(s.model.alias, "agent/claude/claude-opus-5-5");
        assert!(s.plan && !s.costs_more && s.goes_online);
        let s = best(Need::Code, "small", &[]).unwrap();
        assert!(!s.plan && s.costs_more && s.goes_online);
        // Not clearly better, or on a plan already: nothing.
        assert_eq!(best(Need::Hard, "middle", &[]), None);
        assert_eq!(best(Need::Hard, "opus", &[]), None);
        assert_eq!(best(Need::Code, "agent/claude", &plan), None);
        assert_eq!(
            best(Need::Hard, "agent/claude/claude-haiku-5-5", &plan),
            None
        );
        // Pictures go to a model that sees them, and only from one that doesn't.
        assert_eq!(
            best(Need::Pictures, "middle", &[]).unwrap().model.alias,
            "opus"
        );
        assert_eq!(best(Need::Pictures, "opus", &[]), None);
        // Only what is set up.
        let only = [choice("cheap")];
        assert_eq!(
            better_choice(&c, Need::Hard, &chat(&c, "cheap"), &only, &[]),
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
            ev(
                "message",
                "r1",
                json!({"role": "user", "content": "Which bank?"}),
            ),
            ev(
                HANDOVER_EVENT,
                "r1",
                json!({"to": "agent/claude", "why": "hard"}),
            ),
            ev("run.end", "r1", json!({"status": "success"})),
            ev("run.start", "r2", json!({})),
            ev(
                "message",
                "r2",
                json!({"role": "user", "content": "And my repos?"}),
            ),
        ];
        assert!(!agent_rests(&t, now));
        let b = before(&t, "r2").unwrap();
        assert_eq!(
            (b.asked.as_str(), b.need),
            ("Which bank?", Some(Need::Hard))
        );
        t.push(ev(HANDOVER_EVENT, "r2", json!({"to": "agent/claude"})));
        t.push(ev(HANDOVER_EVENT, "r2", json!({"state": "returned"})));
        t.push(ev("run.end", "r2", json!({"status": "success"})));
        t.push(ev("run.start", "r3", json!({})));
        assert!(agent_rests(&t, now));
        let b = before(&t, "r3").unwrap();
        assert_eq!((b.asked.as_str(), b.need), ("And my repos?", None));
        assert!(!agent_rests(&t, now + REST_AFTER_FAILURE_SECS));
        assert_eq!(before(&t[..2], "r1"), None);
    }
}
