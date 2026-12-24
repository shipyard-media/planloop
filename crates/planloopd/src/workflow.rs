//! Built-in coding workflow: pure, deterministic routing, role selection, state transitions,
//! verdict parsing, structural checks, verification command detection, diff packaging, and
//! stage prompt builders.
//!
//! No daemon state, network calls, or subprocesses live here; the runner in `engine` drives
//! I/O using the decisions and transitions computed by this module.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{self, CodingWorkflow, Config, CrossFamily, EscalatePolicy, WorkflowEnabled};

/// Default ordered OpenRouter coding models, used when no subscription coding agent is signed
/// in. A default chain led by an agent never falls back to them (#114): they are paid, so the
/// person opts in by listing them in `workflows.coding.roles.coder`.
pub const DEFAULT_OPENROUTER_CODERS: &[&str] = &[
    "deepseek/deepseek-v4-pro-0813",
    "minimax/minimax-m4",
    "z-ai/glm-5.3",
];

/// Default maximum byte budget for a packaged review diff.
pub const DEFAULT_DIFF_MAX_BYTES: usize = 200_000;

/// Changed-line threshold above which a revision is treated as structural.
pub const STRUCTURAL_LINE_THRESHOLD: usize = 300;

/// Frontier provider preference order for planning and reviewing.
const FRONTIER_PROVIDERS: &[&str] = &["anthropic", "openai", "xai", "gemini"];

/// Subscription coding agent order after the person's own choice (planloop#127): the default
/// coding agent (`exeat.default_agent`, or the one picked in an app) always leads, then these.
const DEFAULT_AGENT_CODERS: &[&str] = &["agent/claude", "agent/grok", "agent/codex", "agent/agy"];

/// The subscription coding agents in the order the coding workflow tries them: the person's
/// default coding agent first, then `DEFAULT_AGENT_CODERS`.
pub(crate) fn agent_coder_order(cfg: &Config) -> Vec<String> {
    let mut order = Vec::new();
    let preferred = cfg.exeat.default_agent();
    if config::SUBSCRIPTION_AGENTS.contains(&preferred) {
        order.push(format!("agent/{preferred}"));
    }
    for a in DEFAULT_AGENT_CODERS {
        if !order.iter().any(|o| o == a) {
            order.push((*a).to_string());
        }
    }
    order
}

/// Lifecycle stages of the built-in coding workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Plan,
    Code,
    Verify,
    Review,
    Revise,
    ReReview,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Code => "code",
            Self::Verify => "verify",
            Self::Review => "review",
            Self::Revise => "revise",
            Self::ReReview => "re_review",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Top-level routing decision for an incoming user message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Code,
    Chat,
}

/// Per-message caller override for workflow selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowOverride {
    #[default]
    Auto,
    Code,
    Chat,
}

/// Error returned when a caller explicitly requests the coding workflow but prerequisites
/// are missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowDecisionError {
    NoGitProject,
    ToolsetsDisallowCoding,
}

impl fmt::Display for WorkflowDecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoGitProject => {
                write!(
                    f,
                    "coding workflow requires a configured git project folder"
                )
            }
            Self::ToolsetsDisallowCoding => {
                write!(
                    f,
                    "coding workflow is unavailable because active toolsets disallow coding tools"
                )
            }
        }
    }
}

impl std::error::Error for WorkflowDecisionError {}

/// Decide whether a user message enters the built-in coding workflow or normal chat.
pub fn decide(
    cfg: &Config,
    content: &str,
    workflow_override: WorkflowOverride,
    has_git_project: bool,
    toolsets_allow_coding: bool,
) -> Result<Decision, WorkflowDecisionError> {
    match workflow_override {
        WorkflowOverride::Chat => Ok(Decision::Chat),
        WorkflowOverride::Code => {
            if !has_git_project {
                return Err(WorkflowDecisionError::NoGitProject);
            }
            if !toolsets_allow_coding {
                return Err(WorkflowDecisionError::ToolsetsDisallowCoding);
            }
            Ok(Decision::Code)
        }
        WorkflowOverride::Auto => match cfg.workflows.coding.enabled {
            WorkflowEnabled::Never => Ok(Decision::Chat),
            WorkflowEnabled::Always => {
                if has_git_project && toolsets_allow_coding {
                    Ok(Decision::Code)
                } else {
                    Ok(Decision::Chat)
                }
            }
            WorkflowEnabled::Auto => {
                if has_git_project && toolsets_allow_coding && looks_like_coding(content) {
                    Ok(Decision::Code)
                } else {
                    Ok(Decision::Chat)
                }
            }
        },
    }
}

/// Like [`decide`], knowing whether this conversation already had a coding run: in Auto mode a
/// follow-up to it ([`continues_coding`]) goes to the coding workflow too, so "It should include
/// tax and tip" after a bill splitter was built edits it instead of hitting a read-only chat turn.
pub fn decide_in_conversation(
    cfg: &Config,
    content: &str,
    workflow_override: WorkflowOverride,
    has_git_project: bool,
    toolsets_allow_coding: bool,
    prior_coding_run: bool,
) -> Result<Decision, WorkflowDecisionError> {
    let d = decide(
        cfg,
        content,
        workflow_override,
        has_git_project,
        toolsets_allow_coding,
    )?;
    if d == Decision::Chat
        && workflow_override == WorkflowOverride::Auto
        && cfg.workflows.coding.enabled == WorkflowEnabled::Auto
        && has_git_project
        && toolsets_allow_coding
        && prior_coding_run
        && continues_coding(content)
    {
        return Ok(Decision::Code);
    }
    Ok(d)
}

/// The approval a message that only sounds like an edit needs before it may switch to the
/// coding workflow.
pub const EDIT_APPROVAL_TOOL: &str = "workflow.code";

/// Policy for [`EDIT_APPROVAL_TOOL`]: `tools.approvals` (`workflow.code`, `workflow.*` or `*`)
/// when it names one, else ask. Unlike other tools it never defaults to allow: an unclear
/// message must not start writing files on its own.
pub fn edit_approval_policy(cfg: &Config) -> config::Policy {
    let a = &cfg.tools.approvals;
    if a.contains_key(EDIT_APPROVAL_TOOL) || a.contains_key("workflow.*") || a.contains_key("*") {
        cfg.tools.policy(EDIT_APPROVAL_TOOL)
    } else {
        config::Policy::Ask
    }
}

/// Whether the conversation had a coding workflow run in the folder it works in now.
/// `coding_folder` is the folder its latest coding run used (`meta.json`); when it names
/// another folder, because the person attached or detached a project since, that coding
/// doesn't make a later message a follow-up here, so an edit-sounding message asks the
/// person first instead of writing unasked. Without it (coding from before it was kept),
/// any earlier coding run counts, as before.
pub fn had_coding_run(
    trace: &[Value],
    coding_folder: Option<&str>,
    current: Option<&std::path::Path>,
) -> bool {
    if !trace.iter().any(|e| e["type"] == "workflow.start") {
        return false;
    }
    match (coding_folder, current) {
        (Some(coded), Some(now)) => same_folder(std::path::Path::new(coded), now),
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn same_folder(a: &std::path::Path, b: &std::path::Path) -> bool {
    let real = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    real(a) == real(b)
}

/// Records the folder a coding workflow is about to run in (`meta.json`).
pub fn record_coding_folder(paths: &crate::paths::Paths, conv: &str, folder: &std::path::Path) {
    let mut meta = crate::conversations::read_meta(paths, conv);
    let real = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    meta.coding_folder = Some(real.display().to_string());
    if let Err(e) = crate::conversations::write_meta(paths, conv, &meta) {
        eprintln!("planloopd: record the coding folder of {conv}: {e}");
    }
}

/// Whether a message, after a coding run in the same conversation and folder, continues that
/// work: it asks for a change ([`asks_to_edit`], or opens with an edit verb such as "add" or
/// "make"), is not a question or small talk, and doesn't ask for a new project. A follow-up
/// that only reads, asks or remarks ("show me the error", "can you list the files?", "try
/// again", "let me think") is not one: it stays in chat.
pub fn continues_coding(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    if body.is_empty() || is_question(body) || is_small_talk(body) || greeting_only(&lower) {
        return false;
    }
    if crate::coding::asks_for_new_project(content) {
        return false;
    }
    asks_to_edit(content) || opens_with_edit_verb(body)
}

/// Whether a message may be asking to change files, for the edit approval in a conversation
/// with no coding run yet: questions ("What does index.html do?"), small talk and negated
/// or "leave it" phrases never are.
pub fn may_ask_to_edit(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    if body.is_empty() || is_question(body) || is_small_talk(body) {
        return false;
    }
    let words: Vec<&str> = body
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    !words
        .iter()
        .any(|w| matches!(*w, "don't" | "dont" | "not" | "never" | "without" | "leave"))
}

/// The message plainly wants code changed or built, whatever else it asks.
pub(crate) fn asks_for_changes(cfg: &Config, content: &str) -> bool {
    asks_to_edit(content)
        || decide(cfg, content, WorkflowOverride::Auto, true, true) == Ok(Decision::Code)
}

/// Greetings, thanks and one-word replies, as a person typed them.
pub(crate) fn only_small_talk(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    body.is_empty() || is_small_talk(body)
}

/// Whether a message is a question or asks for an explanation ("how do I write an html
/// file?", "what is an SVG?", "explain …") rather than giving an instruction. Used by the
/// single-turn artifact fast path (`crate::artifact`).
pub fn is_question_message(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    !body.is_empty() && is_question(body)
}

/// After a coding run, a follow-up that opens with a verb which may or may not change
/// something ("show the totals on the page") and names a file in the workspace: not clearly
/// coding, so the person is asked first.
pub fn maybe_continues_coding(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    if body.is_empty() || is_question(body) || is_small_talk(body) {
        return false;
    }
    if crate::coding::asks_for_new_project(content) {
        return false;
    }
    let Some(v) = lead_verb(body) else {
        return false;
    };
    if !MAYBE_EDIT_LEAD_VERBS.contains(&v) {
        return false;
    }
    // "show me …", "give me …": asking to see something, not to change it.
    let words: Vec<&str> = body.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let after = words
        .iter()
        .position(|w| *w == v)
        .and_then(|i| words.get(i + 1).copied());
    !matches!(after, Some("me" | "us"))
}

/// Wording that asks to change something that already exists: "it should include tax and
/// tip", "make it blue", "change the title", "the page needs a footer", "get rid of the
/// border". Questions ("does it include tax?"), small talk ("hi, how's it?") and negated
/// phrases ("don't change it") are not.
pub fn asks_to_edit(content: &str) -> bool {
    let lower = normalize_intent(content);
    let body = strip_greeting(&lower);
    if body.is_empty() || is_question(body) || is_small_talk(body) {
        return false;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let at = |i: usize| words.get(i).copied().unwrap_or("");
    let negated = |i: usize| {
        let start = i.saturating_sub(2);
        words[start..i]
            .iter()
            .any(|w| matches!(*w, "don't" | "dont" | "not" | "never" | "no" | "without"))
    };
    for i in 0..words.len() {
        let w = at(i);
        let hit = (EDIT_SUBJECTS.contains(&w) && {
            let next = at(i + 1);
            (matches!(next, "should" | "must" | "needs") && {
                // Acceptance remarks, not edits: "that should be fine", "it should work",
                // "that should do it", "it needs no changes".
                let (a, b) = (at(i + 2), at(i + 3));
                match next {
                    "needs" => !matches!(a, "nothing" | "no"),
                    _ => {
                        !(a == "be"
                            && matches!(
                                b,
                                "fine" | "ok" | "okay" | "good" | "great" | "nice" | "enough"
                                    | "all" | "done"
                            )
                            || a == "work"
                            || (a == "do" && b == "it"))
                    }
                }
            })
                || (next == "has" && at(i + 2) == "to")
                // "it would look better in blue" asks for a change; "that would be great"
                // and "it would be nice to know" are remarks.
                || (next == "would" && at(i + 2) == "look")
        }) || (EDIT_OBJECT_VERBS.contains(&w)
            && matches!(
                at(i + 1),
                "it" | "this" | "that" | "the" | "them" | "its" | "these"
            ))
            || (w == "get" && at(i + 1) == "rid" && at(i + 2) == "of")
            || (w == "add"
                && words[i + 1..]
                    .windows(2)
                    .any(|p| p[0] == "to" && matches!(p[1], "it" | "this" | "that" | "the")));
        if hit && !negated(i) {
            return true;
        }
    }
    false
}

/// Things a refinement talks about: "it should …", "the page needs …".
const EDIT_SUBJECTS: &[&str] = &[
    "it",
    "this",
    "that",
    "they",
    "these",
    "those",
    "page",
    "app",
    "site",
    "website",
    "game",
    "button",
    "buttons",
    "form",
    "title",
    "header",
    "footer",
    "layout",
    "design",
    "text",
    "background",
    "menu",
    "table",
    "list",
    "chart",
    "total",
    "calculator",
    "splitter",
    "script",
    "style",
    "styles",
    "colors",
    "colours",
    "font",
];

/// Verbs that change a thing already named: "make it …", "change the …".
const EDIT_OBJECT_VERBS: &[&str] = &[
    "make", "change", "fix", "update", "remove", "rename", "replace", "edit", "tweak", "adjust",
    "move", "resize", "recolor", "recolour", "restyle", "redesign", "hide", "center", "centre",
    "align", "shorten", "lengthen", "simplify", "swap", "turn",
];

/// Verbs that open a follow-up instruction that changes what was built: "add a tip field",
/// "make the button green". Reading, asking and remarking verbs ("show", "list", "give",
/// "use", "try", "let", "keep", "display") are left out: after a coding run they open
/// ordinary follow-ups ("show me the error", "list the files", "try again") that stay chat.
const EDIT_LEAD_VERBS: &[&str] = &[
    "add",
    "make",
    "change",
    "put",
    "set",
    "include",
    "remove",
    "increase",
    "decrease",
    "round",
    "sort",
    "rename",
    "fix",
    "update",
    "move",
    "hide",
    "center",
    "centre",
    "align",
    "color",
    "colour",
    "style",
    "replace",
    "highlight",
    "drop",
    "delete",
    "swap",
    "switch",
    "convert",
    "translate",
    "edit",
    "adjust",
    "tweak",
    "resize",
    "restyle",
    "redesign",
];

/// Follow-up verbs that may or may not change something ("show the amount per person" vs
/// "show me the error"). After a coding run they don't start coding by themselves.
const MAYBE_EDIT_LEAD_VERBS: &[&str] = &["show", "display", "support", "allow", "limit", "default"];

/// A greeting at the start of a message removed, with what follows it: "hi, add a button" ->
/// "add a button", "hey there!" -> "". Only leading greeting words go.
fn strip_greeting(lower: &str) -> &str {
    const GREETINGS: &[&str] = &[
        "hi",
        "hello",
        "hey",
        "howdy",
        "yo",
        "hiya",
        "morning",
        "greetings",
    ];
    let sep = |c: char| c.is_whitespace() || matches!(c, ',' | '!' | '.' | ':' | ';' | '-');
    let s = lower.trim_start();
    let word_end = s
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(s.len());
    let mut first = &s[..word_end];
    let mut rest = &s[word_end..];
    if first == "good" {
        let r = rest.trim_start();
        let e = r
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(r.len());
        if &r[..e] == "morning" {
            first = "morning";
            rest = &r[e..];
        }
    }
    if !GREETINGS.contains(&first) {
        return s;
    }
    // A greeting must end the word ("history" isn't "hi").
    if !rest.is_empty() && !rest.starts_with(sep) {
        return s;
    }
    let mut rest = rest.trim_start_matches(sep);
    if let Some(r) = rest.strip_prefix("there") {
        if r.is_empty() || r.starts_with(sep) {
            rest = r.trim_start_matches(sep);
        }
    }
    rest
}

/// Whether the message is nothing but a greeting.
fn greeting_only(lower: &str) -> bool {
    let s = lower.trim();
    !s.is_empty() && strip_greeting(s).is_empty()
}

fn normalize_intent(content: &str) -> String {
    content
        .trim()
        .to_ascii_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
}

/// A question rather than a request: the usual question openings, or "does/is/can… ?" without
/// a "can you …" style request.
fn is_question(lower: &str) -> bool {
    if QUESTION_ONLY_PREFIXES
        .iter()
        .any(|p| starts_with_phrase(lower, p))
    {
        return true;
    }
    if !lower.trim_end().ends_with('?') {
        return false;
    }
    let mut it = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty());
    let first = it.next().unwrap_or("");
    let second = it.next().unwrap_or("");
    // "can you make the button green?" asks for a change; "can you list the files?" asks
    // to read. Only an edit verb after "you" makes it a request.
    if matches!(first, "can" | "could" | "would" | "will") && matches!(second, "you" | "u") {
        return !opens_with_edit_verb(lower);
    }
    matches!(
        first,
        "does"
            | "do"
            | "did"
            | "is"
            | "are"
            | "was"
            | "were"
            | "can"
            | "could"
            | "would"
            | "will"
            | "should"
            | "has"
            | "have"
            | "who"
            | "when"
            | "which"
            | "how"
            | "what"
            | "why"
            | "where"
            | "isn't"
            | "doesn't"
            | "won't"
    )
}

/// Greetings, thanks and one-word replies: never a request to change anything.
fn is_small_talk(lower: &str) -> bool {
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let Some(first) = words.first() else {
        return true;
    };
    const ONLY: &[&str] = &[
        "thanks",
        "thank",
        "thx",
        "ty",
        "ok",
        "okay",
        "k",
        "cool",
        "nice",
        "great",
        "perfect",
        "awesome",
        "lol",
        "yes",
        "yeah",
        "yep",
        "no",
        "nope",
        "sure",
        "wow",
        "good",
        "amazing",
        "love",
        "excellent",
        "brilliant",
        "neat",
        "done",
        "got",
    ];
    words.len() <= 3 && ONLY.contains(first)
}

fn opens_with_edit_verb(lower: &str) -> bool {
    lead_verb(lower).is_some_and(|v| EDIT_LEAD_VERBS.contains(&v))
}

/// The verb a follow-up opens with, after "also", "please", "can you" and the like.
fn lead_verb(lower: &str) -> Option<&str> {
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let mut i = 0;
    while i < words.len()
        && matches!(
            words[i],
            "also" | "please" | "now" | "and" | "then" | "ok" | "okay" | "pls" | "plz"
        )
    {
        i += 1;
    }
    if matches!(words.get(i), Some(&"can" | &"could" | &"would" | &"will"))
        && matches!(words.get(i + 1), Some(&"you" | &"u"))
    {
        i += 2;
        if words.get(i) == Some(&"please") {
            i += 1;
        }
    }
    words.get(i).copied()
}

const QUESTION_ONLY_PREFIXES: &[&str] = &[
    "what is",
    "what's",
    "whats",
    "what are",
    "what does",
    "what do",
    "what did",
    "why is",
    "why are",
    "why does",
    "why do",
    "why did",
    "why would",
    "how does",
    "how do",
    "how is",
    "how are",
    "how did",
    "explain",
    "describe",
    "summarize",
    "summarise",
    "tell me about",
    "walk me through",
    "can you explain",
    "could you explain",
    "please explain",
    "help me understand",
    "where is",
    "where are",
    "which file",
    "show me how",
];

/// Asking to be reminded of something is never a coding job, whatever the something is.
const REMINDER_PHRASES: &[&str] = &["remind me", "set a reminder", "set an alarm", "set a timer"];

/// Words before "test" that make it an everyday one ("my blood test", "a math test").
const EVERYDAY_TESTS: &[&str] = &[
    "allergy",
    "biology",
    "blood",
    "chemistry",
    "covid",
    "driver's",
    "drivers",
    "driving",
    "dna",
    "drug",
    "english",
    "entrance",
    "eye",
    "french",
    "hearing",
    "history",
    "lab",
    "language",
    "math",
    "maths",
    "medical",
    "physics",
    "practice",
    "pregnancy",
    "road",
    "science",
    "skin",
    "spanish",
    "spelling",
    "stress",
    "swim",
    "taste",
    "vision",
    "vocabulary",
];

const CODE_VERBS: &[&str] = &[
    "implement",
    "add",
    "fix",
    "refactor",
    "build",
    "create",
    "write",
    "update",
    "modify",
    "edit",
    "change",
    "remove",
    "delete",
    "rename",
    "extract",
    "inline",
    "migrate",
    "port",
    "upgrade",
    "optimize",
    "optimise",
    "debug",
    "patch",
    "wire",
    "integrate",
    "scaffold",
    "generate",
    "convert",
    "replace",
    "rewrite",
    "split",
    "merge",
    "move",
    "clean",
    "cleanup",
    "lint",
    "format",
    "bump",
    "pin",
    "expose",
    "support",
    "handle",
    "validate",
    "parse",
    "serialize",
    "deserialize",
    "test",
    "benchmark",
    "profile",
    "ship",
    "enable",
    "disable",
    "introduce",
    "deprecate",
];

const CODE_NOUNS: &[&str] = &[
    "code",
    "codebase",
    "function",
    "fn",
    "func",
    "method",
    "struct",
    "enum",
    "trait",
    "class",
    "interface",
    "module",
    "mod",
    "crate",
    "package",
    "library",
    "lib",
    "binary",
    "bin",
    "cli",
    "api",
    "endpoint",
    "route",
    "handler",
    "middleware",
    "schema",
    "migration",
    "query",
    "sql",
    "test",
    "tests",
    "fixture",
    "fixtures",
    "spec",
    "bug",
    "issue",
    "error",
    "panic",
    "crash",
    "warning",
    "warnings",
    "clippy",
    "compiler",
    "build",
    "ci",
    "workflow",
    "config",
    "parser",
    "lexer",
    "runtime",
    "daemon",
    "server",
    "client",
    "socket",
    "http",
    "sse",
    "json",
    "yaml",
    "toml",
    "regex",
    "type",
    "types",
    "field",
    "property",
    "parameter",
    "arg",
    "args",
    "flag",
    "option",
    "command",
    "subcommand",
    "script",
    "hook",
    "plugin",
    "component",
    "view",
    "widget",
    "page",
    "template",
    "css",
    "html",
    "dom",
    "state",
    "store",
    "cache",
    "index",
    "db",
    "database",
    "table",
    "column",
    "model",
    "controller",
    "service",
    "repo",
    "repository",
    "branch",
    "commit",
    "diff",
    "pr",
    "file",
    "files",
    "dir",
    "directory",
    "path",
    "import",
    "export",
    "dependency",
    "dependencies",
    "cargo",
    "npm",
    "pytest",
    "swift",
    "rust",
    "python",
    "typescript",
    "javascript",
    "golang",
    "git",
    "docker",
    "makefile",
    "auth",
    "token",
    "session",
    "trace",
    "log",
    "logging",
    "metric",
    "metrics",
    "timeout",
    "retry",
    "queue",
    "worker",
    "async",
    "thread",
    "lock",
    "mutex",
    "channel",
    "stream",
    "buffer",
    "loop",
    "algorithm",
    "sort",
    "search",
    "filter",
    "validator",
    "encoder",
    "decoder",
];

const CODE_EXTENSIONS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".swift", ".json", ".yaml", ".yml", ".toml",
    ".sql", ".sh", ".c", ".h", ".cpp", ".hpp", ".java", ".kt", ".rb",
];

fn starts_with_phrase(lower: &str, phrase: &str) -> bool {
    let Some(rest) = lower.strip_prefix(phrase) else {
        return false;
    };
    rest.is_empty()
        || rest
            .chars()
            .next()
            .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_')
}

fn token_looks_like_code_ref(raw_token: &str) -> bool {
    let t = raw_token
        .trim_start_matches(['`', '\'', '"', '(', '[', '—'])
        .trim_end_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | ',' | ';' | ':' | ')' | ']' | '.' | '!' | '?' | '—'
            )
        });
    if t.is_empty() {
        return false;
    }
    if t.contains("::")
        || t.contains('/') && !t.starts_with("http://") && !t.starts_with("https://")
    {
        return true;
    }
    CODE_EXTENSIONS
        .iter()
        .any(|ext| t.ends_with(ext) && t.len() > ext.len())
}

/// Prohibitive negations. Descriptive negations ("doesn't build", "can't compile",
/// "cannot find", "we don't validate") are deliberately excluded.
const NEGATION_CANCEL_WORDS: &[&str] = &[
    "forget",
    "hesitate",
    "fail",
    "neglect",
    "skip",
    "miss",
    "afraid",
    // Descriptive rather than prohibitive: "I don't know why the build fails, fix it".
    "know",
    "understand",
    "think",
];

/// Words skipped between a negator and the action it governs ("do not just create").
const NEGATION_FILLERS: &[&str] = &[
    "please", "just", "ever", "really", "actually", "even", "you", "u", "be",
];

/// Words that may precede an imperative "do not"/"don't"/"never".
const IMPERATIVE_PREFIXES: &[&str] = &["please", "just", "and", "also", "then", "so", "but"];

/// Nouns/adjectives ending in "-ing" whose stem is a coding verb; not action gerunds.
const ING_NOUNS: &[&str] = &[
    "handling",
    "parsing",
    "testing",
    "formatting",
    "logging",
    "string",
    "strings",
    "nothing",
    "anything",
    "something",
    "warning",
    "warnings",
    "setting",
    "settings",
    "encoding",
    "meaning",
    "timing",
    "naming",
    "mapping",
    "routing",
    "caching",
    "training",
    "incoming",
    "existing",
];

/// Action gerunds that are not derived from CODE_VERBS.
const EXTRA_ACTION_GERUNDS: &[&str] = &[
    "making",
    "coding",
    "rendering",
    "producing",
    "doing",
    "outputting",
    "sending",
    "showing",
    "displaying",
    "returning",
    "using",
];

const NEGATION_ARTICLES: &[&str] = &["a", "an", "the", "any", "some"];

/// Output-artifact nouns. A sentence-initial "no <artifact>" ("no web page", "no html file")
/// prohibits producing that artifact; "no output is returned from src/db.rs" describes a bug.
const ARTIFACT_NOUNS: &[&str] = &[
    "page",
    "pages",
    "webpage",
    "webpages",
    "site",
    "website",
    "app",
    "apps",
    "html",
    "css",
    "script",
    "scripts",
    "file",
    "files",
    "code",
    "ui",
    "chart",
    "dashboard",
    "mockup",
];

/// True for gerunds of coding verbs: "writing", "creating", "breaking", "splitting".
/// Nouns ending in "-ing" ("allocations", "handling", "routing", "crashing") are not.
fn is_coding_gerund(word: &str) -> bool {
    if !word.is_ascii() || ING_NOUNS.contains(&word) {
        return false;
    }
    if EXTRA_ACTION_GERUNDS.contains(&word) {
        return true;
    }
    let Some(stem) = word.strip_suffix("ing") else {
        return false;
    };
    if stem.len() < 2 {
        return false;
    }
    let with_e = format!("{stem}e");
    let undoubled = &stem[..stem.len() - 1];
    CODE_VERBS.contains(&stem)
        || CODE_VERBS.contains(&with_e.as_str())
        || (stem.as_bytes()[stem.len() - 1] == stem.as_bytes()[stem.len() - 2]
            && CODE_VERBS.contains(&undoubled))
}

fn is_clause_punct(c: char) -> bool {
    matches!(c, ',' | ';' | '!' | '?' | '\u{2014}' | '\u{2013}')
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NegKind {
    /// "do not", "don't", "never": governs the next action and its object.
    Action,
    /// Sentence-initial "no ...": a prohibition only for output artifacts.
    BareNo,
    /// "instead of"/"rather than"/"without"/"avoid" followed by a coding gerund.
    Gerund,
}

struct WordTok {
    clause: usize,
    negated: bool,
    is_verb: bool,
    is_noun: bool,
    is_artifact: bool,
}

struct Scan {
    words: Vec<WordTok>,
    /// (clause, negated) for file/code references and backtick spans.
    refs: Vec<(usize, bool)>,
    clause: usize,
    sentence_start: bool,
    /// Words since the sentence start.
    sentence_words: usize,
    /// At the start of a clause (sentence start or right after clause punctuation).
    clause_begin: bool,
    /// Words since the clause start.
    clause_words: usize,
    neg: Option<NegKind>,
    /// An action negation has already governed its verb.
    neg_action_seen: bool,
    pending_gerund: bool,
    prev_word: Option<String>,
    do_prev3: Option<String>,
    /// Sentence starts with "don't we/you/i ..." and ends with "?": a question, not a prohibition.
    negative_question: bool,
    /// "why" appeared in the sentence: a following "and never ..." describes ("why it hangs and never parses").
    why_seen: bool,
    prev_prev_word: Option<String>,
    bare_no_words: Vec<String>,
    bare_no_active: bool,
    bare_no_seen: bool,
    /// Clauses where a bare "no <artifact>" prohibition was kept.
    bare_no_prohibited: Vec<usize>,
    bare_no_start: usize,
    bare_no_clause: usize,
    /// Previous word in the text, not cleared at clause boundaries ("please, no web page").
    last_word: Option<String>,
    /// Index of the current word.
    next_index: usize,
    /// (index, clause, is_write) of un-negated coding verbs that count as instructions.
    verbs: Vec<(usize, usize, bool)>,
    /// Write verbs with the word that follows them ("write it", "write a README").
    writes: Vec<(usize, Option<String>)>,
    awaiting_write_object: bool,
    /// Index of the word before the last completed one, for "unit" checks.
    word_texts: Vec<String>,
    /// (index, clause, output artifact) of suppressed nouns/refs.
    suppressed: Vec<(usize, usize, bool)>,
    /// Refs recorded for the current raw segment, awaiting its words.
    pending_refs: usize,
    pending_ref_neg: bool,
    pending_ref_slots: Vec<usize>,
    action_pending: bool,
    segment_next: Option<String>,
    segment_words: Vec<String>,
}

impl Scan {
    fn new() -> Self {
        Self {
            words: Vec::new(),
            refs: Vec::new(),
            clause: 0,
            sentence_start: true,
            sentence_words: 0,
            clause_begin: true,
            clause_words: 0,
            neg: None,
            neg_action_seen: false,
            pending_gerund: false,
            prev_word: None,
            prev_prev_word: None,
            do_prev3: None,
            negative_question: false,
            why_seen: false,
            bare_no_words: Vec::new(),
            bare_no_active: false,
            bare_no_seen: false,
            bare_no_prohibited: Vec::new(),
            bare_no_start: 0,
            bare_no_clause: 0,
            last_word: None,
            next_index: 0,
            verbs: Vec::new(),
            writes: Vec::new(),
            awaiting_write_object: false,
            word_texts: Vec::new(),
            suppressed: Vec::new(),
            pending_refs: 0,
            pending_ref_neg: false,
            pending_ref_slots: Vec::new(),
            action_pending: false,
            segment_next: None,
            segment_words: Vec::new(),
        }
    }

    fn end_clause(&mut self, sentence: bool) {
        self.finish_bare_no();
        self.clause += 1;
        self.neg = None;
        self.neg_action_seen = false;
        self.pending_gerund = false;
        self.prev_word = None;
        self.prev_prev_word = None;
        self.clause_begin = true;
        self.clause_words = 0;
        if sentence {
            self.sentence_start = true;
            self.sentence_words = 0;
            self.why_seen = false;
        }
    }

    /// A sentence-initial "no ..." prohibits only when it names an output artifact
    /// ("no web page", "no html or css") and is not a trailing constraint
    /// ("no code changes please"). Otherwise it describes a problem and keeps its nouns.
    fn finish_bare_no(&mut self) {
        if !self.bare_no_active {
            return;
        }
        self.bare_no_active = false;
        let ws = std::mem::take(&mut self.bare_no_words);
        let constraint = ws
            .first()
            .is_some_and(|w| ARTIFACT_NOUNS.contains(&w.as_str()))
            && ws
                .iter()
                .any(|w| matches!(w.as_str(), "change" | "changes" | "changed"));
        let artifact = ws.iter().any(|w| ARTIFACT_NOUNS.contains(&w.as_str()));
        let descriptive = ws.iter().enumerate().any(|(i, w)| {
            i > 0
                && matches!(
                    w.as_str(),
                    "is" | "are"
                        | "was"
                        | "were"
                        | "runs"
                        | "works"
                        | "loads"
                        | "renders"
                        | "exists"
                        | "appears"
                        | "gets"
                        | "shows"
                        | "happens"
                        | "returned"
                        | "found"
                        | "generated"
                        | "created"
                )
        });
        let keep = artifact && !constraint && !descriptive;
        if keep {
            self.bare_no_prohibited.push(self.bare_no_clause);
        }
        if !keep && !self.bare_no_prohibited.contains(&self.bare_no_clause) {
            let clause = self.bare_no_clause;
            let start = self.bare_no_start.min(self.words.len());
            for w in &mut self.words[start..] {
                if w.clause == clause && w.negated {
                    w.negated = false;
                }
            }
            for r in &mut self.refs {
                if r.0 == clause {
                    r.1 = false;
                }
            }
        }
        if self.neg == Some(NegKind::BareNo) {
            self.neg = None;
        }
    }

    fn start_neg(&mut self, kind: NegKind) {
        self.finish_bare_no();
        self.neg = Some(kind);
        self.neg_action_seen = false;
        if kind == NegKind::BareNo {
            self.bare_no_active = true;
            self.bare_no_seen = true;
            self.bare_no_clause = self.clause;
            self.bare_no_start = self.words.len();
        }
    }

    /// True when "do" (the word before "not") is in imperative position: it starts the
    /// sentence or clause, or follows a prefix such as "please".
    /// "we also do not" / "they just do not": descriptive.
    fn do_subject_descriptive(&self) -> bool {
        let subj = |p: Option<&str>| {
            p.is_some_and(|p| matches!(p, "we" | "i" | "they" | "it" | "you" | "he" | "she"))
        };
        let adv = |p: Option<&str>| {
            p.is_some_and(|p| {
                matches!(
                    p,
                    "also" | "just" | "still" | "currently" | "simply" | "only"
                )
            })
        };
        let pp = self.prev_prev_word.as_deref();
        (adv(pp) && subj(self.do_prev3.as_deref())) || false
    }

    fn do_is_imperative(&self) -> bool {
        // Counters include "do" itself.
        if self.sentence_words <= 1 || self.clause_words <= 1 {
            return true;
        }
        if self
            .prev_prev_word
            .as_deref()
            .is_some_and(|w| matches!(w, "please" | "just"))
        {
            return true;
        }
        if self.clause_words > 3
            && !self
                .prev_prev_word
                .as_deref()
                .is_some_and(|w| matches!(w, "and" | "but" | "or"))
        {
            return false;
        }
        self.prev_prev_word
            .as_deref()
            .is_some_and(|w| IMPERATIVE_PREFIXES.contains(&w))
    }

    fn imperative_position(&self) -> bool {
        if self.sentence_start
            || self.sentence_words == 0
            || self.clause_begin
            || self.clause_words == 0
        {
            return true;
        }
        self.prev_word
            .as_deref()
            .is_some_and(|w| IMPERATIVE_PREFIXES.contains(&w))
    }

    /// Record one raw segment (whitespace-delimited, already split on clause punctuation).
    fn process_raw(&mut self, raw: &str) {
        let trimmed_end = raw.trim_end_matches(['`', '\'', '"', ')', ']']);
        let ends_sentence = trimmed_end.ends_with('.')
            && !matches!(
                trimmed_end.trim_end_matches('.'),
                "e.g" | "i.e" | "etc" | "vs" | "cf"
            );

        if raw.contains('`') {
            self.pending_ref_slots.push(self.refs.len());
            self.refs.push((self.clause, false));
            if self.neg.is_some() || self.pending_gerund {
                self.pending_ref_neg = true;
            }
        }
        if token_looks_like_code_ref(raw) {
            self.pending_ref_slots.push(self.refs.len());
            self.refs.push((self.clause, false));
            if self.neg.is_some() || self.pending_gerund {
                self.pending_ref_neg = true;
            }
        }

        // main's word split (apostrophes split words), keeping negator contractions intact.
        let mut pieces: Vec<String> = Vec::new();
        for part in
            raw.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '\'')
        {
            let part = part.trim_matches('\'');
            if part.is_empty() {
                continue;
            }
            if part.contains('\'') && !matches!(part, "don't") {
                pieces.extend(
                    part.split('\'')
                        .filter(|p| !p.is_empty())
                        .map(str::to_string),
                );
            } else {
                pieces.push(part.to_string());
            }
        }
        self.segment_words = pieces.clone();
        let seg_word_start = self.words.len();
        let cleaned: Vec<String> = pieces
            .iter()
            .map(|p| p.trim_matches('-').to_string())
            .filter(|w| !w.is_empty())
            .collect();
        for (i, word) in cleaned.iter().enumerate() {
            self.segment_next = cleaned.get(i + 1).cloned();
            self.process_word(word.clone());
        }
        self.segment_next = None;

        if !self.pending_ref_slots.is_empty() {
            let any_neg_word = self.words[seg_word_start..].iter().any(|w| w.negated);
            let neg = self.pending_ref_neg || any_neg_word;
            for &slot in &self.pending_ref_slots {
                self.refs[slot].1 = neg;
                if neg {
                    self.suppressed
                        .push((self.next_index, self.refs[slot].0, false));
                    self.pending_refs += 1;
                }
            }
            self.pending_ref_slots.clear();
            self.pending_ref_neg = false;
        }
        if self.pending_refs > 0 {
            let artifact = !self.segment_words.is_empty()
                && self.segment_words.iter().all(|w| {
                    ARTIFACT_NOUNS.contains(&w.as_str()) || NEGATION_ARTICLES.contains(&w.as_str())
                });
            let n = self.suppressed.len();
            for k in 0..self.pending_refs {
                self.suppressed[n - 1 - k].2 = artifact;
            }
            self.pending_refs = 0;
        }

        if ends_sentence {
            self.end_clause(true);
        }
    }

    fn remember(&mut self, word: String) {
        self.last_word = Some(word.clone());
        self.do_prev3 = self.prev_prev_word.clone();
        self.prev_prev_word = self.prev_word.take();
        self.prev_word = Some(word);
        self.sentence_start = false;
        self.sentence_words += 1;
        self.clause_begin = false;
        self.clause_words += 1;
    }

    fn process_word(&mut self, word: String) {
        let w = word.as_str();
        let prev = self.prev_word.clone();
        if w == "why" {
            self.why_seen = true;
        }
        let prev = prev.as_deref();
        let suggestion = prev == Some("why");

        // Contrast words end a negated phrase inside a clause.
        if matches!(w, "but" | "however" | "yet") {
            self.finish_bare_no();
            self.neg = None;
            self.pending_gerund = false;
            self.remember(word);
            return;
        }
        // "and" ends a negated action's object ("do not break tests and fix the bug") but
        // keeps gerund/bare-"no" prohibitions going only until here.
        if w == "and" && self.neg == Some(NegKind::BareNo) {
            self.bare_no_words.push(word.clone());
            self.remember(word);
            return;
        }
        if w == "and" && self.neg.is_some() {
            self.finish_bare_no();
            self.neg = None;
            self.remember(word);
            return;
        }

        if self.pending_gerund {
            if NEGATION_ARTICLES.contains(&w) || matches!(w, "actually" | "just" | "even") {
                self.remember(word);
                return;
            }
            self.pending_gerund = false;
            // "without a file extension" describes a property, not a prohibited output.
            let property = ARTIFACT_NOUNS.contains(&w)
                && matches!(
                    self.segment_next.as_deref(),
                    Some("extension" | "extensions")
                );
            if !property && (is_coding_gerund(w) || ARTIFACT_NOUNS.contains(&w)) {
                self.start_neg(NegKind::Gerund);
                self.push_word(&word, true);
                self.remember(word);
                return;
            }
        }

        let imperative = self.imperative_position();
        let subject_before = prev.is_some_and(|p| {
            matches!(
                p,
                "we" | "i"
                    | "they"
                    | "it"
                    | "you"
                    | "he"
                    | "she"
                    | "this"
                    | "that"
                    | "which"
                    | "also"
                    | "just"
                    | "still"
                    | "currently"
                    | "simply"
                    | "only"
            )
        }) && self.clause_words > 1
            && !self.clause_begin;
        let descriptive_neg = subject_before
            && prev.is_some_and(|p| {
                matches!(
                    p,
                    "we" | "i" | "they" | "it" | "you" | "he" | "she" | "this" | "that" | "which"
                )
            })
            || (subject_before
                && prev.is_some_and(|p| {
                    matches!(
                        p,
                        "also" | "just" | "still" | "currently" | "simply" | "only"
                    )
                })
                && self.prev_prev_word.as_deref().is_some_and(|p| {
                    matches!(
                        p,
                        "we" | "i" | "they" | "it" | "you" | "he" | "she" | "this" | "that"
                    )
                }));
        let action_neg = !suggestion
            && !descriptive_neg
            && !self.negative_question
            && !(w == "never" && prev == Some("and") && self.why_seen)
            && ((matches!(w, "don't" | "dont" | "never") && imperative)
                || (w == "not"
                    && prev == Some("do")
                    && self.do_is_imperative()
                    && !self.prev_prev_word.as_deref().is_some_and(|p| {
                        self.clause_words > 2
                            && matches!(p, "we" | "i" | "they" | "it" | "you" | "he" | "she")
                    })
                    && !self.do_subject_descriptive()));
        let bare_no = w == "no"
            && (self.sentence_start
                || self.sentence_words == 0
                || self.clause_begin
                || self
                    .last_word
                    .as_deref()
                    .is_some_and(|p| matches!(p, "please" | "with" | "and" | "but"))
                // "or no ..." only prohibits at the start of a list of prohibitions
                // ("no html or no css"), not inside a description ("empty or no files").
                || (self.last_word.as_deref() == Some("or") && self.bare_no_seen));
        let instead =
            (w == "of" && prev == Some("instead")) || (w == "than" && prev == Some("rather"));

        if action_neg || bare_no {
            self.start_neg(if bare_no {
                NegKind::BareNo
            } else {
                NegKind::Action
            });
            self.remember(word);
            return;
        }
        if instead || (matches!(w, "without" | "avoid") && self.neg.is_none()) {
            self.pending_gerund = true;
            self.remember(word);
            return;
        }

        if self.neg == Some(NegKind::Action)
            && !self.neg_action_seen
            && NEGATION_CANCEL_WORDS.contains(&w)
        {
            self.neg = None;
            self.remember(word);
            return;
        }

        let mut negated = false;
        self.action_pending = self.neg == Some(NegKind::Action) && !self.neg_action_seen;
        match self.neg {
            Some(NegKind::Action) => {
                negated = true;
                if !self.neg_action_seen && !NEGATION_FILLERS.contains(&w) {
                    self.neg_action_seen = true;
                }
            }
            Some(NegKind::BareNo) => {
                negated = true;
                self.bare_no_words.push(word.clone());
            }
            Some(NegKind::Gerund) => negated = true,
            None => {}
        }
        // A negated action only governs its verb; nouns after it in the same clause are the
        // prohibited object and are suppressed too (handled by "negated" above).
        self.push_word(&word, negated);
        self.remember(word);
    }

    fn push_word(&mut self, word: &str, negated: bool) {
        let idx = self.next_index;
        self.next_index += 1;
        if self.awaiting_write_object {
            if let Some((_, obj)) = self.writes.last_mut() {
                if obj.is_none() {
                    *obj = Some(word.to_string());
                }
            }
            if !matches!(word, "a" | "an" | "the" | "me" | "us" | "some") {
                self.awaiting_write_object = false;
            }
        }
        if word == "write" && !negated {
            self.writes.push((idx, None));
            self.awaiting_write_object = true;
        }
        self.word_texts.push(word.to_string());
        if matches!(word, "test" | "tests")
            && self
                .prev_word
                .as_deref()
                .is_some_and(|p| EVERYDAY_TESTS.contains(&p))
        {
            self.words.push(WordTok {
                clause: self.clause,
                negated,
                is_verb: false,
                is_noun: false,
                is_artifact: false,
            });
            return;
        }
        if CODE_VERBS.contains(&word) && !negated {
            self.verbs.push((idx, self.clause, word == "write"));
        }
        let negated_action_verb = self.neg == Some(NegKind::Action)
            && CODE_VERBS.contains(&word)
            && self.action_pending
            && !NEGATION_FILLERS.contains(&word);
        // "unit testing" is a compound code noun; bare "testing" is everyday usage
        // ("testing out the new pan", "testing soil pH").
        let is_noun = CODE_NOUNS.contains(&word)
            || (word == "testing" && self.prev_word.as_deref() == Some("unit"));
        if is_noun && negated && !negated_action_verb {
            self.suppressed
                .push((idx, self.clause, ARTIFACT_NOUNS.contains(&word)));
        }
        self.words.push(WordTok {
            clause: self.clause,
            negated,
            is_verb: CODE_VERBS.contains(&word),
            is_noun,
            is_artifact: ARTIFACT_NOUNS.contains(&word),
        });
    }

    fn decide(&self) -> bool {
        // Everyday "unit price"/"unit cost"/"unit of ..." is not a coding noun.
        let mut noun_ok: Vec<bool> = self.words.iter().map(|w| w.is_noun).collect();
        for i in 0..self.word_texts.len() {
            if self.word_texts[i] == "unit"
                && self.word_texts.get(i + 1).is_some_and(|n| {
                    matches!(n.as_str(), "price" | "prices" | "cost" | "costs" | "of")
                })
            {
                noun_ok[i] = false;
            }
        }
        // "without a file extension" describes a property: "file" there is not negated.
        let mut ext_fix: Vec<bool> = vec![false; self.words.len()];
        for i in 0..self.word_texts.len() {
            if self.word_texts[i] == "file"
                && self
                    .word_texts
                    .get(i + 1)
                    .is_some_and(|n| matches!(n.as_str(), "extension" | "extensions"))
            {
                ext_fix[i] = true;
            }
        }
        let has_verb = !self.verbs.is_empty() || self.words.iter().any(|w| w.is_verb && !w.negated);
        if !has_verb {
            return false;
        }
        let unneg_noun = self
            .words
            .iter()
            .zip(&noun_ok)
            .enumerate()
            .any(|(i, (w, ok))| *ok && (!w.negated || ext_fix[i]))
            || self.refs.iter().any(|r| !r.1);
        if unneg_noun {
            // "test" and "build" are in both lists. One word is not both what to do and what to
            // do it to: "Kip test: why is the sky blue?" asks for no code (planloop#143).
            let verbs: Vec<usize> = (0..self.words.len())
                .filter(|&i| self.words[i].is_verb && !self.words[i].negated)
                .collect();
            return self.refs.iter().any(|r| !r.1)
                || self
                    .words
                    .iter()
                    .zip(&noun_ok)
                    .enumerate()
                    .any(|(i, (w, ok))| {
                        *ok && (!w.negated || ext_fix[i]) && verbs.iter().any(|&v| v != i)
                    });
        }
        if self.suppressed.is_empty() {
            return false;
        }
        // A suppressed noun/path still counts when a coding instruction appears before it
        // (a trailing constraint: "fix the bug without breaking tests") or in a later clause
        // ("Don't break existing tests, rewrite it"). "write" is also a prose verb
        // ("write a summary, no web page"), so an earlier "write" only restores when its
        // object is a pronoun or a code noun ("write it without modifying config.toml").
        self.suppressed.iter().any(|&(sidx, sclause, artifact)| {
            self.verbs.iter().any(|&(vidx, vclause, is_write)| {
                // A later clause restores a suppressed output artifact ("no web page") only
                // when it points back at it with a pronoun ("fix it").
                if artifact
                    && vidx > sidx
                    && !self.word_texts[vidx + 1..].iter().any(|w| {
                        matches!(
                            w.as_str(),
                            "it" | "them" | "this" | "that" | "these" | "those"
                        )
                    })
                {
                    return false;
                }
                if vidx > sidx || vclause > sclause {
                    return true;
                }
                if vidx >= sidx {
                    return false;
                }
                // An earlier verb restores a suppressed output artifact only when the
                // request before it already names code ("update the parser, no web page").
                if artifact
                    && !self.words[..sidx.min(self.words.len())]
                        .iter()
                        .zip(&noun_ok)
                        .any(|(w, ok)| *ok && !w.negated && !w.is_artifact)
                    && !self.refs.iter().any(|r| !r.1)
                {
                    return false;
                }
                if !is_write {
                    return true;
                }
                self.writes
                    .iter()
                    .filter(|(i, _)| *i == vidx)
                    .any(|(_, obj)| {
                        obj.as_deref().is_some_and(|o| {
                            matches!(
                                o,
                                "it" | "them"
                                    | "this"
                                    | "that"
                                    | "these"
                                    | "those"
                                    | "me"
                                    | "us"
                                    | "something"
                            ) || CODE_NOUNS.contains(&o)
                        })
                    })
            })
        })
    }
}

/// Heuristic classifier for whether a prompt asks to change code.
///
/// Requires both an imperative code verb and a code noun (or file/code reference), and rejects
/// question-only forms such as "what is ...", "explain ...", or "why does ...". Prohibitive
/// negations ("do not create a web page", "don't build an app", "no web page") suppress the
/// coding action and artifact they govern, so chat requests stay in chat (#92).
pub fn looks_like_coding(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if QUESTION_ONLY_PREFIXES
        .iter()
        .any(|p| starts_with_phrase(&lower, p))
    {
        return false;
    }
    let normalized = lower.replace('\u{2019}', "'");
    if REMINDER_PHRASES.iter().any(|p| {
        normalized.find(p).is_some_and(|at| {
            !normalized[..at]
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| CODE_VERBS.contains(&w))
        })
    }) {
        return false;
    }
    let mut scan = Scan::new();
    {
        let mut it = normalized.split_whitespace();
        let first = it
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'');
        let second = it.next().unwrap_or("");
        scan.negative_question = normalized.trim_end().ends_with('?')
            && matches!(first, "don't" | "dont")
            && matches!(second, "we" | "you" | "i" | "they");
    }

    for line in normalized.lines() {
        scan.end_clause(true);
        for raw in line.split_whitespace() {
            let unquoted = raw.trim_start_matches(['"', '\'', '(', '[', '`']);
            if unquoted.starts_with("http://") || unquoted.starts_with("https://") {
                scan.process_raw(raw);
                if raw.chars().last().is_some_and(is_clause_punct) {
                    scan.end_clause(false);
                }
                continue;
            }
            let mut start = 0;
            let mut in_backtick = false;
            for (idx, ch) in raw.char_indices() {
                if ch == '`' {
                    in_backtick = !in_backtick;
                }
                if is_clause_punct(ch) && !in_backtick {
                    if idx > start {
                        scan.process_raw(&raw[start..idx]);
                    }
                    scan.end_clause(false);
                    start = idx + ch.len_utf8();
                }
            }
            if start < raw.len() {
                scan.process_raw(&raw[start..]);
            }
        }
    }
    scan.end_clause(true);
    scan.decide()
}

/// "Remind me to …": about the reminder, whatever it is for.
pub(crate) fn asks_for_reminder(content: &str) -> bool {
    let lower = content.to_lowercase().replace('\u{2019}', "'");
    REMINDER_PHRASES.iter().any(|p| lower.contains(p))
}

/// One of these lowercase words names something in code ("function", "tests").
pub(crate) fn names_code(words: &[String]) -> bool {
    words.iter().any(|w| {
        let w = w.as_str();
        CODE_NOUNS.contains(&w) || w.strip_suffix('s').is_some_and(|w| CODE_NOUNS.contains(&w))
    })
}

/// Model vendor / training family used to enforce cross-family review independence.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Family {
    Anthropic,
    OpenAi,
    Xai,
    Google,
    DeepSeek,
    MiniMax,
    ZAi,
    Qwen,
    Meta,
    Mistral,
    Custom(String),
    Unknown,
}

impl Family {
    /// True only when both families are known and distinct.
    ///
    /// Returns `false` if either side is `Family::Unknown`, since independence cannot be proven.
    pub fn is_different_from(&self, other: &Self) -> bool {
        !matches!(self, Self::Unknown) && !matches!(other, Self::Unknown) && self != other
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Xai => "xai",
            Self::Google => "google",
            Self::DeepSeek => "deepseek",
            Self::MiniMax => "minimax",
            Self::ZAi => "z-ai",
            Self::Qwen => "qwen",
            Self::Meta => "meta",
            Self::Mistral => "mistral",
            Self::Custom(s) => s.as_str(),
            Self::Unknown => "unknown",
        }
    }
}

fn family_from_vendor_slug(vendor: &str) -> Family {
    match vendor {
        "anthropic" => Family::Anthropic,
        "openai" => Family::OpenAi,
        "x-ai" | "xai" => Family::Xai,
        "google" | "gemini" => Family::Google,
        "deepseek" => Family::DeepSeek,
        "minimax" => Family::MiniMax,
        "z-ai" | "zai" | "zhipu" | "zhipuai" => Family::ZAi,
        "qwen" => Family::Qwen,
        "meta-llama" | "meta" => Family::Meta,
        "mistralai" | "mistral" => Family::Mistral,
        "" => Family::Unknown,
        other => Family::Custom(other.to_string()),
    }
}

fn matches_openai_o_series(name: &str) -> bool {
    for prefix in ["o1", "o3", "o4"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.is_empty()
                || rest.starts_with('-')
                || rest.starts_with('.')
                || rest.starts_with('_')
            {
                return true;
            }
        }
    }
    false
}

fn family_from_model_id(model_id: &str) -> Family {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Family::Unknown;
    }
    if let Some((vendor, rest)) = lower.split_once('/') {
        let by_vendor = family_from_vendor_slug(vendor);
        if !matches!(by_vendor, Family::Unknown | Family::Custom(_)) {
            return by_vendor;
        }
        let by_name = family_from_bare_model_name(rest);
        if !matches!(by_name, Family::Unknown) {
            return by_name;
        }
        return by_vendor;
    }
    family_from_bare_model_name(&lower)
}

fn has_model_token(name: &str, prefixes: &[&str]) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|seg| prefixes.iter().any(|p| seg.starts_with(p)))
}

fn family_from_bare_model_name(name: &str) -> Family {
    if name.contains("claude") {
        Family::Anthropic
    } else if name.contains("gpt") || name.contains("codex") || matches_openai_o_series(name) {
        Family::OpenAi
    } else if name.contains("grok") {
        Family::Xai
    } else if name.contains("gemini") || name.contains("gemma") {
        Family::Google
    } else if name.contains("qwen") {
        Family::Qwen
    } else if has_model_token(name, &["llama", "codellama"]) {
        Family::Meta
    } else if name.contains("deepseek") {
        Family::DeepSeek
    } else if name.contains("mistral")
        || name.contains("mixtral")
        || name.contains("codestral")
        || name.contains("devstral")
    {
        Family::Mistral
    } else if has_model_token(name, &["glm", "chatglm"]) {
        Family::ZAi
    } else if name.contains("minimax") {
        Family::MiniMax
    } else {
        Family::Unknown
    }
}

/// Infer the model family from an alias and its optional resolved upstream model id.
pub fn model_family(alias: &str, resolved_model: Option<&str>) -> Family {
    let lower = alias.trim().to_ascii_lowercase();
    if lower == "agent/claude" || lower.starts_with("anthropic/") {
        return Family::Anthropic;
    }
    if lower == "agent/codex" || lower.starts_with("openai/") {
        return Family::OpenAi;
    }
    if lower == "agent/grok" || lower.starts_with("xai/") {
        return Family::Xai;
    }
    if lower == "agent/agy" || lower.starts_with("gemini/") || lower == "frontier/gemini" {
        return Family::Google;
    }
    // `agent/<cli>/<model_id>`: the family of the model it names when that is clear (Antigravity
    // can run Claude models too), else the CLI's own family.
    if let Some((cli, Some(model))) = config::parse_subscription_model_alias(&lower) {
        let by_model = family_from_model_id(model);
        if !matches!(by_model, Family::Unknown) {
            return by_model;
        }
        return match cli {
            "claude" => Family::Anthropic,
            "codex" => Family::OpenAi,
            "grok" => Family::Xai,
            "agy" => Family::Google,
            _ => Family::Unknown,
        };
    }
    if let Some(rest) = lower.strip_prefix("openrouter/") {
        if let Some((vendor, _)) = rest.split_once('/') {
            return family_from_vendor_slug(vendor);
        }
    }
    if let Some(model) = resolved_model {
        let f = family_from_model_id(model);
        if !matches!(f, Family::Unknown) {
            return f;
        }
    }
    if let Some(rest) = lower.strip_prefix("groq/") {
        return family_from_model_id(rest);
    }
    Family::Unknown
}

/// Concrete role assignments returned by `select_roles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRoles {
    pub planner: String,
    pub coder: String,
    pub reviewer: String,
    pub rereviewer: String,
    /// Ordered remaining coder candidates for quota-overflow fallback.
    pub coder_fallbacks: Vec<String>,
    /// Ordered remaining reviewer candidates for fallback on repeated invalid verdicts.
    pub reviewer_fallbacks: Vec<String>,
    /// True when reviewer family is known and distinct from coder family.
    pub cross_family_satisfied: bool,
}

/// Reviewer and rereviewer choices resolved for a specific coder alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerSelection {
    pub reviewer: String,
    pub rereviewer: String,
    /// Ordered remaining reviewer candidates for fallback on repeated invalid verdicts.
    pub reviewer_fallbacks: Vec<String>,
    /// True when reviewer family is known and distinct from coder family.
    pub cross_family_satisfied: bool,
}

/// Failure modes for `select_roles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleSelectError {
    NoAvailableCandidate { role: &'static str },
    CrossFamilyUnavailable { coder: String, coder_family: Family },
}

impl fmt::Display for RoleSelectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAvailableCandidate { role } => {
                write!(f, "no available model candidate for workflow role `{role}`")
            }
            Self::CrossFamilyUnavailable {
                coder,
                coder_family,
            } => {
                write!(
                    f,
                    "cross-family review is required, but no reviewer from a different family than coder `{coder}` ({coder_family:?}) is available"
                )
            }
        }
    }
}

impl std::error::Error for RoleSelectError {}

struct Availability {
    active_providers: BTreeSet<String>,
    bare_providers: BTreeSet<String>,
    discovered_egress: Vec<String>,
    discovered_set: BTreeSet<String>,
    agents: BTreeSet<String>,
}

impl Availability {
    fn new(available_egress: &[String], available_agents: &[String]) -> Self {
        let mut active_providers = BTreeSet::new();
        let mut bare_providers = BTreeSet::new();
        let mut discovered_egress = Vec::new();
        let mut discovered_set = BTreeSet::new();

        for entry in available_egress {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((provider, _)) = config::parse_discovered_alias(trimmed) {
                active_providers.insert(provider.to_string());
                if discovered_set.insert(trimmed.to_string()) {
                    discovered_egress.push(trimmed.to_string());
                }
            } else if !trimmed.contains('/') {
                active_providers.insert(trimmed.to_string());
                bare_providers.insert(trimmed.to_string());
            }
        }

        let mut agents = BTreeSet::new();
        for a in available_agents {
            let trimmed = a.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("agent/") {
                agents.insert(trimmed.to_string());
            } else {
                agents.insert(format!("agent/{trimmed}"));
            }
        }

        Self {
            active_providers,
            bare_providers,
            discovered_egress,
            discovered_set,
            agents,
        }
    }

    fn is_available(&self, cfg: &Config, alias: &str) -> bool {
        if alias.starts_with("agent/") {
            // An explicit config.yaml alias named `agent/...` keeps its own availability.
            if !cfg.models.aliases.contains_key(alias) {
                // `agent/<cli>/<model_id>` is available whenever its CLI is signed in.
                if let Some((cli, _)) = config::parse_subscription_model_alias(alias) {
                    return self.agents.contains(&format!("agent/{cli}"));
                }
            }
            return self.agents.contains(alias)
                || cfg
                    .models
                    .aliases
                    .get(alias)
                    .is_some_and(|a| match a.egress_provider() {
                        Some(p) => self.active_providers.contains(p),
                        None => a.is_local(),
                    });
        }
        if let Some(a) = cfg.models.aliases.get(alias) {
            return match a.egress_provider() {
                Some(p) => self.active_providers.contains(p),
                None => a.is_local(),
            };
        }
        if let Some((provider, model_id)) = config::parse_discovered_alias(alias) {
            if self.discovered_set.contains(alias) {
                return true;
            }
            if self.bare_providers.contains(provider)
                && crate::model::is_usable_chat_model(provider, model_id)
            {
                return true;
            }
        }
        false
    }
}

fn resolved_model_for<'a>(cfg: &'a Config, alias: &'a str) -> Option<&'a str> {
    if let Some(a) = cfg.models.aliases.get(alias) {
        Some(a.model.as_str())
    } else if let Some((_, model_id)) = config::parse_discovered_alias(alias) {
        Some(model_id)
    } else {
        None
    }
}

/// Check whether a candidate model or agent alias is currently available.
pub fn is_candidate_available(
    cfg: &Config,
    alias: &str,
    available_egress: &[String],
    available_agents: &[String],
) -> bool {
    let avail = Availability::new(available_egress, available_agents);
    avail.is_available(cfg, alias)
}

pub fn family_for_alias(cfg: &Config, alias: &str) -> Family {
    let f = model_family(alias, resolved_model_for(cfg, alias));
    if !matches!(f, Family::Unknown) {
        return f;
    }
    if let Some(provider) = cfg
        .models
        .aliases
        .get(alias)
        .and_then(|a| a.egress_provider())
    {
        return match provider {
            "anthropic" => Family::Anthropic,
            "openai" => Family::OpenAi,
            "xai" => Family::Xai,
            "gemini" => Family::Google,
            _ => Family::Unknown,
        };
    }
    Family::Unknown
}

fn frontier_candidates(cfg: &Config, avail: &Availability) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for provider in FRONTIER_PROVIDERS {
        if !avail.active_providers.contains(*provider) {
            continue;
        }
        // Prefer configured aliases first.
        for (name, alias) in &cfg.models.aliases {
            if alias.egress_provider() == Some(*provider) && seen.insert(name.clone()) {
                out.push(name.clone());
            }
        }
        // Then discovered egress models for this provider.
        for disc in &avail.discovered_egress {
            if let Some((p, _)) = config::parse_discovered_alias(disc) {
                if p == *provider && seen.insert(disc.clone()) {
                    out.push(disc.clone());
                }
            }
        }
    }

    out
}

fn has_rereviewer_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for seg in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(seg, "haiku" | "mini" | "flash" | "fast" | "glm") {
            return true;
        }
    }
    false
}

fn is_fast_rereviewer_candidate(cfg: &Config, alias: &str) -> bool {
    has_rereviewer_keyword(alias)
        || resolved_model_for(cfg, alias).is_some_and(has_rereviewer_keyword)
}

fn push_unique(out: &mut Vec<String>, seen: &mut BTreeSet<String>, value: String) {
    if seen.insert(value.clone()) {
        out.push(value);
    }
}

/// Select concrete model/agent aliases for every role in the coding workflow.
///
/// `available_egress` may contain discovered egress aliases (`"anthropic/claude-sonnet-4-5"`,
/// `"openrouter/deepseek/deepseek-v4-pro-0813"`) and/or bare active provider slugs
/// (`"anthropic"`, `"openai"`, `"openrouter"`). `available_agents` may contain bare agent
/// names (`"claude"`, `"codex"`) or `"agent/<name>"` aliases.
pub fn select_roles(
    cfg: &Config,
    available_egress: &[String],
    available_agents: &[String],
) -> Result<SelectedRoles, RoleSelectError> {
    let avail = Availability::new(available_egress, available_agents);
    let wf = &cfg.workflows.coding;
    let frontier = frontier_candidates(cfg, &avail);

    // 1. Planner
    let planner = if !wf.roles.planner.is_empty() {
        wf.roles
            .planner
            .iter()
            .find(|c| avail.is_available(cfg, c))
            .cloned()
            .ok_or(RoleSelectError::NoAvailableCandidate { role: "planner" })?
    } else if let Some(first) = frontier.first() {
        first.clone()
    } else if avail.is_available(cfg, &cfg.models.default) {
        cfg.models.default.clone()
    } else if let Some(fb) = cfg
        .models
        .fallback
        .iter()
        .find(|fb| avail.is_available(cfg, fb))
    {
        fb.clone()
    } else {
        return Err(RoleSelectError::NoAvailableCandidate { role: "planner" });
    };

    // 2. Coder + ordered fallback chain
    let mut coder_chain = Vec::new();
    let mut coder_seen = BTreeSet::new();
    if !wf.roles.coder.is_empty() {
        for cand in &wf.roles.coder {
            if avail.is_available(cfg, cand) {
                push_unique(&mut coder_chain, &mut coder_seen, cand.clone());
            }
        }
    } else {
        // Subscription coding agents first, the person's own choice leading.
        for agent in agent_coder_order(cfg) {
            if avail.is_available(cfg, &agent) {
                push_unique(&mut coder_chain, &mut coder_seen, agent);
            }
        }
        // #114: a chain led by a subscription agent never falls back into paid models on its
        // own. Paid OpenRouter coders lead the default chain only when no subscription agent is
        // signed in; to fall back from an agent to a paid model, list it in
        // `workflows.coding.roles.coder`. When the agents run out, the workflow asks the person.
        let subscription_led = !coder_chain.is_empty();
        // OpenRouter coding models in canonical order.
        for or_model in DEFAULT_OPENROUTER_CODERS {
            if subscription_led {
                break;
            }
            if let Some((name, _)) = cfg.models.aliases.iter().find(|(_, a)| {
                a.egress_provider() == Some("openrouter")
                    && a.model == *or_model
                    && avail.active_providers.contains("openrouter")
            }) {
                push_unique(&mut coder_chain, &mut coder_seen, name.clone());
            } else {
                let disc = format!("openrouter/{or_model}");
                if avail.is_available(cfg, &disc) {
                    push_unique(&mut coder_chain, &mut coder_seen, disc);
                }
            }
        }
        // First local alias (plus remaining local aliases as fallbacks).
        for (name, alias) in &cfg.models.aliases {
            if alias.is_local() {
                push_unique(&mut coder_chain, &mut coder_seen, name.clone());
            }
        }
        // Finally models.default if available (unless it is paid and an agent leads).
        if avail.is_available(cfg, &cfg.models.default)
            && (!subscription_led || is_unmetered_coder(cfg, &cfg.models.default))
        {
            push_unique(
                &mut coder_chain,
                &mut coder_seen,
                cfg.models.default.clone(),
            );
        }
    }

    let coder = coder_chain
        .first()
        .cloned()
        .ok_or(RoleSelectError::NoAvailableCandidate { role: "coder" })?;
    let coder_fallbacks = coder_chain.into_iter().skip(1).collect();

    let rev = select_reviewer_with_availability(cfg, &coder, &planner, &avail, &frontier)?;

    Ok(SelectedRoles {
        planner,
        coder,
        reviewer: rev.reviewer,
        rereviewer: rev.rereviewer,
        coder_fallbacks,
        reviewer_fallbacks: rev.reviewer_fallbacks,
        cross_family_satisfied: rev.cross_family_satisfied,
    })
}

/// Whether a coder alias runs without per-token API billing: a subscription CLI agent
/// (`agent/<cli>` or `agent/<cli>/<model>`, unless a config.yaml alias shadows that name) or a
/// loopback local model. Everything else (exeat egress aliases, discovered `provider/model`
/// aliases such as `openrouter/deepseek/...`) counts as paid.
pub fn is_unmetered_coder(cfg: &Config, alias: &str) -> bool {
    match cfg.models.aliases.get(alias) {
        Some(a) => a.egress_provider().is_none() && a.is_local(),
        None => config::parse_subscription_model_alias(alias.trim()).is_some(),
    }
}

/// Whether the person listed `alias` in `workflows.coding.roles.coder` themselves, which opts
/// it in as a fallback coder even when it is paid.
pub fn is_configured_coder(cfg: &Config, alias: &str) -> bool {
    cfg.workflows.coding.roles.coder.iter().any(|c| c == alias)
}

/// Whether `alias` names the unmodified `agy` subscription agent, bare (`agent/agy`) or with
/// a model (`agent/agy/<model>`). A config.yaml alias that happens to be named `agent/agy...`
/// is an ordinary model alias, not the agy CLI.
pub fn is_agy_selection(cfg: &Config, alias: &str) -> bool {
    !cfg.models.aliases.contains_key(alias)
        && matches!(
            config::parse_subscription_model_alias(alias.trim()),
            Some(("agy", _))
        )
}

/// The alias a coding stage uses for unmodified `agy` with its per-stage default model:
/// `agent/agy/gemini-4-neon-high` for planning and review, `agent/agy/gemini-4-hydrogen-high`
/// for implementation and revision.
fn agy_stage_alias(model: &str) -> String {
    config::subscription_model_alias("agy", model)
}

/// Whether a subscription agent can review code: planloop's own arguments keep it from writing
/// (`subscription_agent_command_args`, `PlanOrReview`). Codex and Grok Build have none.
pub fn can_review(agent: &str) -> bool {
    matches!(agent, "agy" | "claude")
}

/// Config to select coding workflow roles from when the conversation's selected model is an
/// `agent/agy` alias (#85).
///
/// The coding workflow otherwise picks roles only from `workflows.coding.roles` and its
/// built-in defaults, so a conversation that chose `agent/agy/gemini-4-neon-medium` still ran
/// `frontier/haiku`, `agent/claude` and `xai/grok-4`. When `selected` names agy and agy is
/// available, every role that neither `config.yaml` nor the app settings (`PUT
/// /v1/workflows/coding`) configured explicitly gets agy's per-stage default instead:
/// planner, reviewer and rereviewer `agent/agy/gemini-4-neon-high`, coder
/// `agent/agy/gemini-4-hydrogen-high`. Explicitly configured roles are kept as written.
/// Reviewer and rereviewer are left alone under `cross_family: require`, which asks for a
/// reviewer from another model family.
///
/// Returns `cfg` unchanged when `selected` is not an agy alias or agy is unavailable. The
/// returned config is carried by the workflow run, so later reviewer re-selection after a
/// coder fallback or escalation follows the same role choices.
pub fn config_for_selected_model(
    cfg: &Config,
    selected: &str,
    available_agents: &[String],
) -> Config {
    let mut out = cfg.clone();
    // A conversation running on a subscription agent (`agent/<cli>[/<model>]`) codes with that
    // same agent when it is ready, ahead of the default coding agent (planloop#127).
    if !cfg.models.aliases.contains_key(selected) {
        if let Some((agent, _)) = config::parse_subscription_model_alias(selected.trim()) {
            if is_candidate_available(cfg, &format!("agent/{agent}"), &[], available_agents) {
                out.exeat.default_agent = Some(agent.to_string());
            }
        }
    }
    // Claude plans and reviews on the subscription too (planloop#142): otherwise the first API
    // provider with a key plans, which charges for it, or fails the job when that key is bad.
    let selected = selected.trim();
    if !cfg.models.aliases.contains_key(selected)
        && matches!(
            config::parse_subscription_model_alias(selected),
            Some(("claude", _))
        )
        && is_candidate_available(cfg, "agent/claude", &[], available_agents)
    {
        let require_cross = cfg.workflows.coding.cross_family == config::CrossFamily::Require;
        let roles = &mut out.workflows.coding.roles;
        if roles.planner.is_empty() {
            roles.planner = vec![selected.to_string()];
        }
        if !require_cross {
            if roles.reviewer.is_empty() {
                roles.reviewer = vec![selected.to_string()];
            }
            if roles.rereviewer.is_empty() {
                roles.rereviewer = vec![selected.to_string()];
            }
        }
        return out;
    }
    if !is_agy_selection(cfg, selected)
        || !is_candidate_available(cfg, "agent/agy", &[], available_agents)
    {
        return out;
    }
    let plan_review = agy_stage_alias(crate::agy::DEFAULT_PLAN_REVIEW_MODEL);
    let code = agy_stage_alias(crate::agy::DEFAULT_CODE_MODEL);
    let require_cross = cfg.workflows.coding.cross_family == config::CrossFamily::Require;
    let roles = &mut out.workflows.coding.roles;
    if roles.planner.is_empty() {
        roles.planner = vec![plan_review.clone()];
    }
    if roles.coder.is_empty() {
        roles.coder = vec![code];
    }
    if !require_cross {
        if roles.reviewer.is_empty() {
            roles.reviewer = vec![plan_review.clone()];
        }
        if roles.rereviewer.is_empty() {
            roles.rereviewer = vec![plan_review];
        }
    }
    out
}

/// Re-evaluate reviewer and rereviewer selection against the coder that actually ran
/// (for example after quota overflow switches the coder to a fallback from another family).
pub fn select_reviewer_for_coder(
    cfg: &Config,
    coder: &str,
    planner: &str,
    available_egress: &[String],
    available_agents: &[String],
) -> Result<ReviewerSelection, RoleSelectError> {
    let avail = Availability::new(available_egress, available_agents);
    let frontier = frontier_candidates(cfg, &avail);
    select_reviewer_with_availability(cfg, coder, planner, &avail, &frontier)
}

fn select_reviewer_with_availability(
    cfg: &Config,
    coder: &str,
    planner: &str,
    avail: &Availability,
    frontier: &[String],
) -> Result<ReviewerSelection, RoleSelectError> {
    let wf = &cfg.workflows.coding;
    let coder_family = family_for_alias(cfg, coder);

    // Reviewer (respecting cross_family).
    // Subscription coding agents planloop can't keep from writing (codex, grok) are never
    // eligible as reviewers or re-reviewers. The others are when configured, when the
    // conversation runs on them, or when no API/local reviewer exists.
    let is_review_eligible = |c: &str| {
        let allowed =
            config::parse_subscription_model_alias(c).is_none_or(|(agent, _)| can_review(agent));
        allowed && avail.is_available(cfg, c)
    };
    let reviewer_pool: Vec<String> = if !wf.roles.reviewer.is_empty() {
        let pool: Vec<String> = wf
            .roles
            .reviewer
            .iter()
            .filter(|c| is_review_eligible(c))
            .cloned()
            .collect();
        if pool.is_empty() {
            return Err(RoleSelectError::NoAvailableCandidate { role: "reviewer" });
        }
        pool
    } else if !frontier.is_empty() {
        frontier.to_vec()
    } else if is_review_eligible(&cfg.models.default) {
        vec![cfg.models.default.clone()]
    } else if is_review_eligible(planner) {
        vec![planner.to_string()]
    } else {
        return Err(RoleSelectError::NoAvailableCandidate { role: "reviewer" });
    };

    let (ordered_reviewers, cross_family_satisfied) = match wf.cross_family {
        CrossFamily::Off => {
            let diff = family_for_alias(cfg, &reviewer_pool[0]).is_different_from(&coder_family);
            (reviewer_pool, diff)
        }
        CrossFamily::Prefer => {
            let mut diff_cands = Vec::new();
            let mut same_cands = Vec::new();
            for c in reviewer_pool {
                if family_for_alias(cfg, &c).is_different_from(&coder_family) {
                    diff_cands.push(c);
                } else {
                    same_cands.push(c);
                }
            }
            let satisfied = !diff_cands.is_empty();
            diff_cands.extend(same_cands);
            (diff_cands, satisfied)
        }
        CrossFamily::Require => {
            let diff_cands: Vec<String> = reviewer_pool
                .into_iter()
                .filter(|c| family_for_alias(cfg, c).is_different_from(&coder_family))
                .collect();
            if diff_cands.is_empty() {
                return Err(RoleSelectError::CrossFamilyUnavailable {
                    coder: coder.to_string(),
                    coder_family,
                });
            }
            (diff_cands, true)
        }
    };

    let reviewer = ordered_reviewers[0].clone();
    let reviewer_fallbacks = ordered_reviewers.into_iter().skip(1).collect();

    // Rereviewer
    let rereviewer = if !wf.roles.rereviewer.is_empty() {
        let pool: Vec<String> = wf
            .roles
            .rereviewer
            .iter()
            .filter(|c| is_review_eligible(c))
            .cloned()
            .collect();
        if pool.is_empty() {
            return Err(RoleSelectError::NoAvailableCandidate { role: "rereviewer" });
        }
        match wf.cross_family {
            CrossFamily::Off => pool[0].clone(),
            CrossFamily::Prefer => pool
                .iter()
                .find(|c| family_for_alias(cfg, c).is_different_from(&coder_family))
                .cloned()
                .unwrap_or_else(|| pool[0].clone()),
            CrossFamily::Require => pool
                .iter()
                .find(|c| family_for_alias(cfg, c).is_different_from(&coder_family))
                .cloned()
                .ok_or_else(|| RoleSelectError::CrossFamilyUnavailable {
                    coder: coder.to_string(),
                    coder_family: coder_family.clone(),
                })?,
        }
    } else {
        // Scan all available non-agent candidates: configured aliases first, then frontier
        // discovered, then remaining discovered egress.
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        for name in cfg.models.aliases.keys() {
            if avail.is_available(cfg, name) {
                push_unique(&mut candidates, &mut seen, name.clone());
            }
        }
        for c in frontier {
            push_unique(&mut candidates, &mut seen, c.clone());
        }
        for c in &avail.discovered_egress {
            push_unique(&mut candidates, &mut seen, c.clone());
        }

        candidates
            .into_iter()
            .find(|c| {
                is_fast_rereviewer_candidate(cfg, c)
                    && (wf.cross_family == CrossFamily::Off
                        || family_for_alias(cfg, c).is_different_from(&coder_family))
            })
            .unwrap_or_else(|| reviewer.clone())
    };

    Ok(ReviewerSelection {
        reviewer,
        rereviewer,
        reviewer_fallbacks,
        cross_family_satisfied,
    })
}

/// Terminal workflow status, matching `workflow.end.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStatus {
    Approved,
    Escalated,
    Stopped,
    Failed,
    Cancelled,
}

/// Why the state machine requested escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationReason {
    MaxVerifyFixes,
    VerifyNoProgress,
    MaxRevisions,
    ReviewNoProgress,
    Structural,
    QuotaExhausted,
}

/// Action chosen according to `EscalatePolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationAction {
    EscalateModel { retry_stage: Stage },
    AskUser,
    Stop,
}

/// Pure state carried across workflow stage transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowState {
    pub stage: Stage,
    pub revisions: u32,
    pub verify_fixes: u32,
    pub max_revisions: u32,
    pub max_verify_fixes: u32,
    pub escalate: EscalatePolicy,
    pub consecutive_verify_no_progress: u32,
    pub model_escalated: bool,
    pub prior_blocker_ids: Vec<String>,
}

impl WorkflowState {
    pub fn new(cfg: &CodingWorkflow) -> Self {
        Self {
            stage: Stage::Plan,
            revisions: 0,
            verify_fixes: 0,
            max_revisions: cfg.max_revisions(),
            max_verify_fixes: cfg.max_verify_fixes(),
            escalate: cfg.escalate,
            consecutive_verify_no_progress: 0,
            model_escalated: false,
            prior_blocker_ids: Vec::new(),
        }
    }
}

/// Input event fed to `next_stage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageEvent {
    PlanComplete,
    PlanFailed {
        reason: String,
    },
    CodeComplete,
    CoderOverflow {
        has_fallback: bool,
    },
    CodeFailed {
        reason: String,
    },
    VerifyComplete {
        ok: bool,
        made_progress: bool,
    },
    VerifySkipped,
    ReviewComplete {
        approved: bool,
        structural: bool,
        blocker_ids: Vec<String>,
        no_progress: bool,
    },
    ReviewFailed {
        reason: String,
    },
    Cancelled,
}

/// Output transition returned by `next_stage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    Next {
        stage: Stage,
        state: WorkflowState,
    },
    FallbackCoder {
        stage: Stage,
        state: WorkflowState,
    },
    Escalate {
        reason: EscalationReason,
        action: EscalationAction,
        state: WorkflowState,
    },
    End {
        status: WorkflowStatus,
        reason: Option<String>,
        state: WorkflowState,
    },
}

fn escalate_transition(
    mut state: WorkflowState,
    reason: EscalationReason,
    retry_stage: Stage,
) -> Transition {
    let action = match state.escalate {
        EscalatePolicy::ModelThenAsk => {
            if !state.model_escalated && reason != EscalationReason::QuotaExhausted {
                state.model_escalated = true;
                state.stage = retry_stage;
                EscalationAction::EscalateModel { retry_stage }
            } else {
                EscalationAction::AskUser
            }
        }
        EscalatePolicy::Ask => EscalationAction::AskUser,
        EscalatePolicy::Stop => EscalationAction::Stop,
    };
    Transition::Escalate {
        reason,
        action,
        state,
    }
}

/// Pure state transition table for `plan -> code -> verify -> review -> revise -> re_review`.
pub fn next_stage(state: &WorkflowState, event: StageEvent) -> Transition {
    let mut next = state.clone();

    if matches!(event, StageEvent::Cancelled) {
        return Transition::End {
            status: WorkflowStatus::Cancelled,
            reason: None,
            state: next,
        };
    }

    match (state.stage, event) {
        (Stage::Plan, StageEvent::PlanComplete) => {
            next.stage = Stage::Code;
            Transition::Next {
                stage: Stage::Code,
                state: next,
            }
        }
        (Stage::Plan, StageEvent::PlanFailed { reason }) => Transition::End {
            status: WorkflowStatus::Failed,
            reason: Some(reason),
            state: next,
        },
        (Stage::Code | Stage::Revise, StageEvent::CodeComplete) => {
            next.stage = Stage::Verify;
            Transition::Next {
                stage: Stage::Verify,
                state: next,
            }
        }
        (Stage::Code | Stage::Revise, StageEvent::CoderOverflow { has_fallback: true }) => {
            Transition::FallbackCoder {
                stage: state.stage,
                state: next,
            }
        }
        (
            Stage::Code | Stage::Revise,
            StageEvent::CoderOverflow {
                has_fallback: false,
            },
        ) => escalate_transition(next, EscalationReason::QuotaExhausted, state.stage),
        (Stage::Code | Stage::Revise, StageEvent::CodeFailed { reason }) => Transition::End {
            status: WorkflowStatus::Failed,
            reason: Some(reason),
            state: next,
        },
        (
            Stage::Verify,
            StageEvent::VerifyComplete { ok: true, .. } | StageEvent::VerifySkipped,
        ) => {
            next.consecutive_verify_no_progress = 0;
            let review_stage = if next.revisions == 0 {
                Stage::Review
            } else {
                Stage::ReReview
            };
            next.stage = review_stage;
            Transition::Next {
                stage: review_stage,
                state: next,
            }
        }
        (
            Stage::Verify,
            StageEvent::VerifyComplete {
                ok: false,
                made_progress,
            },
        ) => {
            let fix_stage = if next.revisions == 0 {
                Stage::Code
            } else {
                Stage::Revise
            };
            if made_progress {
                next.consecutive_verify_no_progress = 0;
            } else {
                next.consecutive_verify_no_progress += 1;
            }
            if next.verify_fixes >= 1 && !made_progress {
                return escalate_transition(next, EscalationReason::VerifyNoProgress, fix_stage);
            }
            if next.verify_fixes >= next.max_verify_fixes {
                return escalate_transition(next, EscalationReason::MaxVerifyFixes, fix_stage);
            }
            next.verify_fixes += 1;
            next.stage = fix_stage;
            Transition::Next {
                stage: fix_stage,
                state: next,
            }
        }
        (Stage::Review | Stage::ReReview, StageEvent::ReviewComplete { approved: true, .. }) => {
            Transition::End {
                status: WorkflowStatus::Approved,
                reason: None,
                state: next,
            }
        }
        (
            Stage::Review | Stage::ReReview,
            StageEvent::ReviewComplete {
                approved: false,
                structural,
                blocker_ids,
                no_progress,
            },
        ) => {
            if structural {
                return escalate_transition(next, EscalationReason::Structural, Stage::Revise);
            }
            if no_progress {
                return escalate_transition(
                    next,
                    EscalationReason::ReviewNoProgress,
                    Stage::Revise,
                );
            }
            if next.revisions >= next.max_revisions {
                return escalate_transition(next, EscalationReason::MaxRevisions, Stage::Revise);
            }
            next.revisions += 1;
            next.consecutive_verify_no_progress = 0;
            next.prior_blocker_ids = blocker_ids;
            next.stage = Stage::Revise;
            Transition::Next {
                stage: Stage::Revise,
                state: next,
            }
        }
        (Stage::Review | Stage::ReReview, StageEvent::ReviewFailed { reason }) => Transition::End {
            status: WorkflowStatus::Failed,
            reason: Some(reason),
            state: next,
        },
        (stage, ev) => Transition::End {
            status: WorkflowStatus::Failed,
            reason: Some(format!("unexpected event {ev:?} in stage {stage}")),
            state: next,
        },
    }
}

/// Review decision emitted by the reviewer or rereviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    RequestChanges,
}

/// Category of a review blocker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockerKind {
    Bug,
    Test,
    Spec,
    Security,
    Style,
}

/// One actionable blocker in a review verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocker {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    pub issue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    pub kind: BlockerKind,
    #[serde(default)]
    pub structural: bool,
}

/// Re-reviewer verification of one prior blocker id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerCheck {
    pub id: String,
    pub fixed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Structured review verdict matching `urn:planloop:schema:1:review-verdict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub verdict: Verdict,
    pub summary: String,
    #[serde(default)]
    pub blockers: Vec<Blocker>,
    #[serde(default)]
    pub checks: Vec<BlockerCheck>,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Failure modes for `parse_verdict`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictParseError {
    NoJsonFound,
    InvalidJson(String),
    SchemaViolation(Vec<String>),
}

impl fmt::Display for VerdictParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoJsonFound => write!(f, "no JSON object found in review output"),
            Self::InvalidJson(e) => write!(f, "invalid JSON in review output: {e}"),
            Self::SchemaViolation(errs) => {
                write!(
                    f,
                    "review verdict failed schema validation: {}",
                    errs.join("; ")
                )
            }
        }
    }
}

impl std::error::Error for VerdictParseError {}

/// Extract the first fenced code block body, if any.
fn extract_fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_fence = &rest[start + 3..];
        let Some(nl) = after_fence.find('\n') else {
            break;
        };
        let body_start = &after_fence[nl + 1..];
        let Some(end) = body_start.find("```") else {
            break;
        };
        blocks.push(&body_start[..end]);
        rest = &body_start[end + 3..];
    }
    blocks
}

fn scan_json_objects_for_verdict(
    text: &str,
    first_schema_err: &mut Option<Vec<String>>,
    first_json_err: &mut Option<String>,
) -> Option<ReviewVerdict> {
    for (idx, ch) in text.char_indices() {
        if ch != '{' {
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&text[idx..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(val)) if val.is_object() => {
                let errs = planloop_contract::validate_review_verdict(&val);
                if errs.is_empty() {
                    if let Ok(verdict) = serde_json::from_value::<ReviewVerdict>(val) {
                        return Some(verdict);
                    }
                } else if first_schema_err.is_none() {
                    *first_schema_err = Some(errs);
                }
            }
            Some(Err(e)) if first_json_err.is_none() => {
                *first_json_err = Some(e.to_string());
            }
            _ => {}
        }
    }
    None
}

/// Extract a fenced or bare JSON object from reviewer output that validates against
/// `review-verdict.schema.json`, and deserialize it into `ReviewVerdict`.
///
/// Keeps scanning subsequent fenced blocks and bare JSON objects when an earlier JSON
/// snippet in prose fails schema validation.
pub fn parse_verdict(text: &str) -> Result<ReviewVerdict, VerdictParseError> {
    let mut first_schema_err: Option<Vec<String>> = None;
    let mut first_json_err: Option<String> = None;

    for block in extract_fenced_blocks(text) {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(verdict) =
            scan_json_objects_for_verdict(trimmed, &mut first_schema_err, &mut first_json_err)
        {
            return Ok(verdict);
        }
    }

    if let Some(verdict) =
        scan_json_objects_for_verdict(text, &mut first_schema_err, &mut first_json_err)
    {
        return Ok(verdict);
    }

    if let Some(errs) = first_schema_err {
        Err(VerdictParseError::SchemaViolation(errs))
    } else if let Some(e) = first_json_err {
        Err(VerdictParseError::InvalidJson(e))
    } else {
        Err(VerdictParseError::NoJsonFound)
    }
}

fn normalize_rel_path(path: &str) -> &str {
    path.trim().trim_start_matches("./")
}

fn file_matches_deliverable(file: &str, deliverable: &str) -> bool {
    let f = normalize_rel_path(file);
    let raw_d = normalize_rel_path(deliverable);
    if raw_d.is_empty() {
        return false;
    }
    if f == raw_d {
        return true;
    }
    if let Some(prefix) = raw_d.strip_suffix("/**") {
        let prefix = prefix.trim_end_matches('/');
        return f == prefix || f.starts_with(&format!("{prefix}/"));
    }
    if let Some(prefix) = raw_d.strip_suffix("/*") {
        let prefix = prefix.trim_end_matches('/');
        return f.starts_with(&format!("{prefix}/"));
    }
    let d_dir = raw_d.trim_end_matches('/');
    f.starts_with(&format!("{d_dir}/"))
}

/// Detect whether a revision crossed structural boundaries requiring escalation.
///
/// Returns `true` when:
/// - `changed_lines > 300`,
/// - any blocker in `verdict` sets `structural == true`,
/// - any blocker id repeats one from `prior_blocker_ids`, or
/// - `plan_deliverables` is non-empty and any file in `diff_files` falls outside them.
pub fn is_structural(
    diff_files: &[String],
    changed_lines: usize,
    plan_deliverables: &[String],
    verdict: &ReviewVerdict,
    prior_blocker_ids: &[String],
) -> bool {
    if changed_lines > STRUCTURAL_LINE_THRESHOLD {
        return true;
    }
    if verdict.blockers.iter().any(|b| b.structural) {
        return true;
    }
    if verdict
        .blockers
        .iter()
        .any(|b| prior_blocker_ids.iter().any(|prior| prior == &b.id))
    {
        return true;
    }
    if !plan_deliverables.is_empty()
        && diff_files.iter().any(|file| {
            !plan_deliverables
                .iter()
                .any(|d| file_matches_deliverable(file, d))
        })
    {
        return true;
    }
    false
}

fn is_npm_placeholder_test(script: &str) -> bool {
    let lower = script.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.contains("no test specified")
        || lower == "exit 1"
        || lower.ends_with("&& exit 1")
        || lower.ends_with("; exit 1")
}

/// Auto-detect default build/test verification commands for a project directory.
pub fn detect_verify_commands(project_dir: &Path) -> Vec<String> {
    if project_dir.join("Cargo.toml").is_file() {
        if project_dir.join("Cargo.lock").is_file() {
            return vec![
                "cargo build --locked".to_string(),
                "cargo test --workspace --locked".to_string(),
            ];
        }
        return vec![
            "cargo build".to_string(),
            "cargo test --workspace".to_string(),
        ];
    }
    if project_dir.join("Package.swift").is_file() {
        return vec!["swift build".to_string(), "swift test".to_string()];
    }
    let pkg_json = project_dir.join("package.json");
    if pkg_json.is_file() {
        if let Ok(text) = std::fs::read_to_string(&pkg_json) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(scripts) = val.get("scripts").and_then(Value::as_object) {
                    let has_test = scripts
                        .get("test")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !is_npm_placeholder_test(s));
                    if has_test {
                        let has_build = scripts
                            .get("build")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        let mut cmds = Vec::new();
                        if has_build {
                            cmds.push("npm run build".to_string());
                        }
                        cmds.push("npm test".to_string());
                        return cmds;
                    }
                }
            }
        }
    }
    if project_dir.join("go.mod").is_file() {
        return vec!["go build ./... && go test ./...".to_string()];
    }
    if project_dir.join("pyproject.toml").is_file() {
        return vec!["python3 -m pytest".to_string()];
    }
    for name in ["Makefile", "makefile"] {
        let path = project_dir.join(name);
        if path.is_file() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let has_test_target = text.lines().any(|line| {
                    line.starts_with("test:")
                        || line.strip_prefix("test").is_some_and(|rest| {
                            rest.starts_with(' ') && rest.trim_start().starts_with(':')
                        })
                });
                if has_test_target {
                    return vec!["make test".to_string()];
                }
            }
        }
    }
    Vec::new()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Package the plan, verification summary, diff stat, and per-file diffs into a single review
/// prompt payload capped at `max_bytes`.
///
/// Files matching `deliverables` are prioritized ahead of other files. Any file whose diff does
/// not fit in the remaining budget is listed with `[truncated]`.
pub fn package_diff(
    plan_body: &str,
    verify_summary: &str,
    diff_stat: &str,
    file_diffs: &[(String, String)],
    deliverables: &[String],
    max_bytes: usize,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }

    let mut out = String::new();
    out.push_str("## Plan\n");
    out.push_str(plan_body.trim_end());
    out.push_str("\n\n## Verification\n");
    out.push_str(verify_summary.trim_end());
    out.push_str("\n\n## Diff Stat\n");
    out.push_str(diff_stat.trim_end());
    out.push_str("\n\n## Diffs\n");

    if out.len() >= max_bytes {
        let cut = floor_char_boundary(&out, max_bytes);
        out.truncate(cut);
        return out;
    }

    // Prioritize deliverable files first, preserving relative order within each bucket.
    let mut ordered: Vec<(&(String, String), bool)> = Vec::with_capacity(file_diffs.len());
    for item in file_diffs {
        if deliverables
            .iter()
            .any(|d| file_matches_deliverable(&item.0, d))
        {
            ordered.push((item, true));
        }
    }
    for item in file_diffs {
        if !deliverables
            .iter()
            .any(|d| file_matches_deliverable(&item.0, d))
        {
            ordered.push((item, false));
        }
    }

    let marker_reserve_cap = (max_bytes / 4).min(2048);

    for (i, ((path, diff), is_deliverable)) in ordered.iter().enumerate() {
        let remaining_markers_len: usize = ordered[i + 1..]
            .iter()
            .map(|((p, _), _)| format!("\n### {p} [truncated]\n").len())
            .sum();
        let reserve = remaining_markers_len.min(marker_reserve_cap);

        let full_section = format!("\n### {path}\n{diff}\n");
        if out.len() + full_section.len() + reserve <= max_bytes {
            out.push_str(&full_section);
        } else {
            // For oversized deliverables (or a single-file diff), include a UTF-8-safe head
            // slice up to the remaining budget instead of dropping the whole file.
            let mut wrote_head = false;
            if *is_deliverable || ordered.len() == 1 {
                let header = format!("\n### {path}\n");
                let trailer = "\n[truncated]\n";
                let budget = max_bytes.saturating_sub(out.len() + reserve);
                if budget > header.len() + trailer.len() {
                    let avail = budget - header.len() - trailer.len();
                    let cut = floor_char_boundary(diff, avail);
                    if cut > 0 {
                        out.push_str(&header);
                        out.push_str(&diff[..cut]);
                        out.push_str(trailer);
                        wrote_head = true;
                    }
                }
            }
            if !wrote_head {
                let marker = format!("\n### {path} [truncated]\n");
                if out.len() + marker.len() <= max_bytes {
                    out.push_str(&marker);
                } else {
                    break;
                }
            }
        }
    }

    out
}

/// Structured sections parsed from a planner Markdown reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedPlan {
    pub deliverables: Vec<String>,
    pub required_tests: Vec<String>,
    pub verify_commands: Vec<String>,
    pub steps: Vec<String>,
}

fn strip_list_marker(line: &str) -> Option<&str> {
    let t = line.trim();
    if let Some(r) = t
        .strip_prefix("- [ ] ")
        .or_else(|| t.strip_prefix("- [x] "))
        .or_else(|| t.strip_prefix("- [X] "))
        .or_else(|| t.strip_prefix("- "))
        .or_else(|| t.strip_prefix("* "))
    {
        return Some(r.trim());
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 2 {
        if let Some(r) = t[digits..]
            .strip_prefix(". ")
            .or_else(|| t[digits..].strip_prefix(") "))
        {
            return Some(r.trim());
        }
    }
    None
}

fn clean_plan_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('`') {
        if let Some(end) = rest.find('`') {
            return rest[..end].trim().to_string();
        }
    }
    // Strip trailing description after " — " / " - " / ": " for path items.
    let head = trimmed
        .split(" — ")
        .next()
        .unwrap_or(trimmed)
        .split(" - ")
        .next()
        .unwrap_or(trimmed)
        .split(": ")
        .next()
        .unwrap_or(trimmed);
    head.trim().trim_matches('`').to_string()
}

/// A Deliverables or Required tests bullet as a relative file path, or nothing when it isn't
/// one (#148). The planner sometimes writes sentences there ("The old blue #1e63e9 no longer
/// appears"), or "None.", and no file will ever have those names: they must never be required.
/// A backticked token is the path when it looks like one; otherwise the bullet's first word,
/// before any description, has to.
fn plan_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bare = trimmed
        .trim_matches(|c: char| c.is_ascii_punctuation() && c != '/')
        .to_ascii_lowercase();
    if matches!(
        bare.as_str(),
        "" | "none" | "n/a" | "na" | "nothing" | "not applicable"
    ) || bare.starts_with("none ")
        || bare.starts_with("no ")
    {
        return None;
    }
    // A path in backticks anywhere in the bullet: "Update `index.html` for the colors".
    let mut rest = trimmed;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        let token = after[..end].trim();
        if looks_like_relative_path(token) {
            return Some(token.to_string());
        }
        rest = &after[end + 1..];
    }
    let head = clean_plan_token(trimmed);
    looks_like_relative_path(&head).then_some(head)
}

/// One relative path with no spaces, no `..` and not absolute, naming a file with an extension
/// (`tests/a.test.js`), a folder (`tests/`), or a well-known file without one (`Makefile`).
fn looks_like_relative_path(token: &str) -> bool {
    let t = token.trim();
    if t.is_empty()
        || t.chars().any(char::is_whitespace)
        || t.starts_with('/')
        || t.starts_with('~')
        || t.contains("://")
        || t.split('/').any(|part| part == "..")
        || !t
            .chars()
            .all(|c| c.is_alphanumeric() || "._-/+@".contains(c))
    {
        return false;
    }
    if t.ends_with('/') {
        return t.len() > 1;
    }
    let name = t.rsplit('/').next().unwrap_or(t);
    const KNOWN: &[&str] = &[
        "Makefile",
        "Dockerfile",
        "Justfile",
        "Rakefile",
        "Gemfile",
        "Procfile",
        "LICENSE",
        "README",
    ];
    if KNOWN.contains(&name) {
        return true;
    }
    match name.rsplit_once('.') {
        // A dotfile such as `.eslintrc`.
        Some(("", ext)) => !ext.is_empty(),
        Some((_, ext)) => {
            (1..=10).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && ext.chars().any(|c| c.is_ascii_alphabetic())
        }
        None => false,
    }
}

fn is_shell_fence_lang(lang: &str) -> bool {
    matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "" | "sh" | "bash" | "zsh" | "shell" | "console" | "posix" | "dash"
    )
}

fn has_unbalanced_quotes(s: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ => {}
        }
    }
    in_single || in_double
}

/// Guard against executing manual-check prose lines (such as "Open index.html in a browser"
/// or "A: verify sliders work") as shell commands during verification.
pub(crate) fn is_plausible_shell_command(raw: &str, from_code_span: bool) -> bool {
    let s = raw.trim().strip_prefix("$ ").unwrap_or(raw.trim()).trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.starts_with('#') {
        return false;
    }
    if has_unbalanced_quotes(s) {
        return false;
    }
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return false;
    };
    // Prose labels like "A:", "Manual:", "Step 1:", "Note:".
    if first.ends_with(':') {
        return false;
    }
    // Capitalized English sentence openers ("Open ...", "Verify ...", "Manually ..."),
    // while still allowing env var prefixes like `FOO=1 cargo test`.
    if first.chars().next().is_some_and(|c| c.is_ascii_uppercase()) && !first.contains('=') {
        return false;
    }
    // Sentence-ending punctuation after a plain word ("in a browser.", "works?").
    if let Some(last) = tokens.last() {
        if let Some(stem) = last
            .strip_suffix('.')
            .or_else(|| last.strip_suffix('?'))
            .or_else(|| last.strip_suffix('!'))
        {
            if stem.len() >= 3 && stem.chars().all(|c| c.is_ascii_alphabetic()) {
                return false;
            }
        }
    }
    if !from_code_span {
        // Unquoted multi-word prose bullets without any flags, paths, or shell operators.
        let has_shell_marker = s.contains('/')
            || s.contains('=')
            || s.contains('|')
            || s.contains("&&")
            || s.contains(';')
            || s.contains('>')
            || tokens.iter().skip(1).any(|t| t.starts_with('-'));
        if tokens.len() >= 5 && !has_shell_marker {
            return false;
        }
    }
    true
}

fn extract_verify_command_from_bullet(item: &str) -> Option<String> {
    let trimmed = item.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('`') {
        if let Some(end) = rest.find('`') {
            let cmd = rest[..end].trim();
            let cmd = cmd.strip_prefix("$ ").unwrap_or(cmd).trim();
            return is_plausible_shell_command(cmd, true).then(|| cmd.to_string());
        }
        return None;
    }
    let cmd = trimmed.strip_prefix("$ ").unwrap_or(trimmed).trim();
    is_plausible_shell_command(cmd, false).then(|| cmd.to_string())
}

/// Parse `## Deliverables`, `## Required tests`, `## Verify`, and `## Steps` sections from
/// the planner's Markdown plan.
pub fn parse_plan_sections(markdown: &str) -> ParsedPlan {
    #[derive(Clone, Copy)]
    enum Section {
        None,
        Deliverables,
        RequiredTests,
        Verify,
        Steps,
    }
    let mut section = Section::None;
    let mut out = ParsedPlan::default();
    let mut in_code_fence = false;
    let mut shell_fence = false;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if in_code_fence {
                in_code_fence = false;
                shell_fence = false;
            } else {
                in_code_fence = true;
                let lang = fence_rest.split_whitespace().next().unwrap_or("");
                shell_fence = is_shell_fence_lang(lang);
            }
            continue;
        }
        if !in_code_fence && trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim().to_ascii_lowercase();
            section = if heading.starts_with("deliverable") {
                Section::Deliverables
            } else if heading.starts_with("required test") || heading == "tests" {
                Section::RequiredTests
            } else if heading.starts_with("verify") || heading.starts_with("verification") {
                Section::Verify
            } else if heading.starts_with("step") || heading.starts_with("implementation step") {
                Section::Steps
            } else {
                Section::None
            };
            continue;
        }
        match section {
            Section::None => {}
            Section::Deliverables => {
                if let Some(path) = strip_list_marker(raw_line).and_then(plan_path) {
                    out.deliverables.push(path);
                }
            }
            Section::RequiredTests => {
                if let Some(path) = strip_list_marker(raw_line).and_then(plan_path) {
                    out.required_tests.push(path);
                }
            }
            Section::Verify => {
                if in_code_fence {
                    if shell_fence {
                        let cmd = trimmed.strip_prefix("$ ").unwrap_or(trimmed).trim();
                        if is_plausible_shell_command(cmd, true) {
                            out.verify_commands.push(cmd.to_string());
                        }
                    }
                } else if let Some(item) = strip_list_marker(raw_line) {
                    if let Some(cmd) = extract_verify_command_from_bullet(item) {
                        out.verify_commands.push(cmd);
                    }
                }
            }
            Section::Steps => {
                if let Some(item) = strip_list_marker(raw_line) {
                    let s = item.trim().trim_matches('*').trim();
                    if s.len() >= 3 && !s.ends_with(':') {
                        out.steps.push(s.to_string());
                    }
                }
            }
        }
    }

    if out.steps.is_empty() {
        out.steps = crate::steps::parse_steps(markdown);
    }

    out
}

/// System prompt for the planner stage of the coding workflow.
pub fn planner_prompt() -> &'static str {
    "You are the planner in a structured coding workflow. Do not edit code directly.\n\
Inspect any attached images or files carefully and incorporate their actual contents into the plan.\n\
Produce a concise, concrete Markdown implementation plan using these exact headings:\n\
## Goal\n\
Short goal and non-goals.\n\
## Deliverables\n\
- Exact relative file paths to create or modify.\n\
## Required tests\n\
- Exact relative test file paths that must be created or modified, one per line, nothing else on the line. If no test files are needed, write `- none`.\n\
## Verify\n\
- Exact, executable shell commands only (in backticks or a ```sh block). Never include manual browser checks or prose instructions here. For Node.js tests, pass explicit test files or globs (for example `node --test tests/*.test.js`), not a bare directory.\n\
## Steps\n\
- [ ] Ordered implementation steps.\n\
Keep the plan tightly scoped to the user's request and existing repository conventions."
}

/// What a planner puts before the one line that is for the person, not for the job.
pub const OPENING: &str = "For the user:";

/// The line for the person in what a planner wrote (`Voice::planner_opening_rule`), and the text
/// without it. It counts only before the plan's first heading.
pub fn take_opening(text: &str) -> (Option<String>, String) {
    let bare = |l: &str| {
        l.trim_start_matches(|c: char| c.is_whitespace() || "*_>`".contains(c))
            .to_string()
    };
    let at = text
        .lines()
        .take_while(|l| !l.trim_start().starts_with('#'))
        .position(|l| {
            bare(l)
                .get(..OPENING.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(OPENING))
        });
    let Some(at) = at else {
        return (None, text.to_string());
    };
    let line = bare(text.lines().nth(at).unwrap_or(""))[OPENING.len()..]
        .trim_matches(|c: char| c.is_whitespace() || "*_`".contains(c))
        .to_string();
    let rest: Vec<&str> = text
        .lines()
        .enumerate()
        .filter(|(i, _)| *i != at)
        .map(|(_, l)| l)
        .collect();
    let rest = rest.join("\n").trim_start_matches('\n').to_string();
    (Some(line).filter(|l| !l.is_empty()), rest)
}

/// System prompt for the independent reviewer stage of the coding workflow.
pub fn reviewer_prompt() -> &'static str {
    "You are an independent code reviewer in a structured coding workflow.\n\
Review the diff against the original user request (including any attached images), the plan, verification output, and repository standards. Return request_changes with a spec blocker if the implementation ignores or drifts from the user's original request or attached images.\n\
Respond with ONLY a JSON object conforming to urn:planloop:schema:1:review-verdict:\n\
{\n\
  \"verdict\": \"approve\" | \"request_changes\",\n\
  \"summary\": \"concise summary\",\n\
  \"blockers\": [\n\
    {\n\
      \"id\": \"b1\",\n\
      \"file\": \"path/to/file\",\n\
      \"line\": 42,\n\
      \"issue\": \"what is wrong\",\n\
      \"fix\": \"how to fix it\",\n\
      \"kind\": \"bug\" | \"test\" | \"spec\" | \"security\" | \"style\",\n\
      \"structural\": false\n\
    }\n\
  ],\n\
  \"notes\": [\"optional non-blocking observation\"]\n\
}\n\
When verdict is \"approve\", blockers MUST be empty. Set structural to true if fixing the issue requires an architectural or out-of-scope change."
}

/// System prompt for the fast re-reviewer stage after a revision.
pub fn rereviewer_prompt() -> &'static str {
    "You are the re-reviewer in a structured coding workflow.\n\
Verify every prior blocker id against the updated diff and verification results.\n\
Respond with ONLY a JSON object conforming to urn:planloop:schema:1:review-verdict:\n\
{\n\
  \"verdict\": \"approve\" | \"request_changes\",\n\
  \"summary\": \"concise summary\",\n\
  \"checks\": [\n\
    { \"id\": \"b1\", \"fixed\": true, \"evidence\": \"where and how it was fixed\" }\n\
  ],\n\
  \"blockers\": [],\n\
  \"notes\": []\n\
}\n\
Include a check entry for each prior blocker id. When verdict is \"approve\", blockers MUST be empty. If any blocker remains unfixed or a regression was introduced, return \"request_changes\" with blockers."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_intent_routes_follow_ups_but_not_greetings_or_questions() {
        // The issue's follow-up, after a coding run.
        assert!(asks_to_edit("It should include tax and tip"));
        assert!(continues_coding("It should include tax and tip"));
        // "show" may only ask to see something ("show me the error"), so it isn't clearly coding.
        assert!(!continues_coding("Also show the amount per person"));
        assert!(continues_coding("can you make the button green"));
        assert!(continues_coding("add a reset button"));
        // Greetings, thanks and questions never are.
        for m in [
            "hi, how's it?",
            "hi",
            "Hello!",
            "thanks!",
            "ok",
            "looks great",
            "what does it do?",
            "does it include tax?",
            "explain how the tip is split",
            "",
        ] {
            assert!(!asks_to_edit(m), "{m}");
            assert!(!continues_coding(m), "{m}");
        }
        // A new project is not a follow-up (looks_like_coding decides it on its own).
        assert!(!continues_coding("start a new project for a todo app"));
        // Negated.
        assert!(!asks_to_edit("don't change it"));
        // Clear edits to something that exists, in a conversation with no coding yet.
        assert!(asks_to_edit("make it blue"));
        assert!(asks_to_edit("The page needs a footer"));
        assert!(asks_to_edit("get rid of the border"));
        assert!(asks_to_edit("Change the title to Split the Bill"));
        // Everyday requests aren't edits.
        for m in [
            "tell me a joke",
            "make me a packing list for Paris",
            "remind me at 5",
        ] {
            assert!(!asks_to_edit(m), "{m}");
        }
    }

    #[test]
    fn bosun_review_ordinary_follow_ups_after_coding_stay_chat() {
        // Bosun's probe cases: none of these may start coding after a coding run.
        for m in [
            "let me think",
            "show me the error",
            "can you list the files?",
            "could you give me a summary?",
            "ok, keep that in mind",
            "list the files",
            "try again",
            "use the second option",
            "That would be great, thanks!",
            "It would be nice to know",
        ] {
            assert!(!continues_coding(m), "{m}");
            assert!(!asks_to_edit(m), "{m}");
        }
        // Real follow-up edits still continue.
        for m in [
            "It should include tax and tip",
            "can you make the button green?",
            "add a reset button",
            "please fix the footer",
            "it would look better in blue",
        ] {
            assert!(continues_coding(m), "{m}");
        }
        // A "show" follow-up is not clearly coding.
        assert!(!continues_coding("Also show the amount per person"));
        assert!(maybe_continues_coding("Also show the amount per person"));
        assert!(!maybe_continues_coding("show me the error?"));
    }

    #[test]
    fn bosun_review_compliments_are_not_edits() {
        for m in [
            "That would be great, thanks!",
            "It would be nice to know",
            "This would be awesome",
            "that would be great",
        ] {
            assert!(!asks_to_edit(m), "{m}");
            assert!(!continues_coding(m), "{m}");
        }
    }

    #[test]
    fn bosun_review_acceptance_remarks_are_not_edits() {
        for m in [
            "that should be fine",
            "That should be fine.",
            "it should be ok",
            "this should be okay",
            "this should be good",
            "that should be great",
            "it should be nice",
            "it should be enough",
            "this should be all",
            "it should be done",
            "that should work",
            "that must work",
            "that should do it",
            "that needs nothing",
            "it needs no changes",
        ] {
            assert!(!asks_to_edit(m), "{m}");
            assert!(!continues_coding(m), "{m}");
        }
        for m in [
            "it should be blue",
            "the page should be responsive",
            "it should include tax and tip",
            "the button must be bigger",
            "the page needs a footer",
        ] {
            assert!(asks_to_edit(m), "{m}");
        }
    }

    #[test]
    fn bosun_review_greeting_prefixed_edits_are_edits() {
        for m in [
            "Hi, it should include tax and tip",
            "Hey, add a reset button",
            "hello! make it blue",
            "Good morning, the page needs a footer",
            "hey there, change the title to Split the Bill",
        ] {
            assert!(asks_to_edit(m) || continues_coding(m), "{m}");
            assert!(continues_coding(m), "{m}");
        }
        assert!(asks_to_edit("Hi, it should include tax and tip"));
        // Greetings alone, and greeting small talk, still aren't.
        for m in ["hi", "hi, how's it?", "hey there!", "Hello!", "hi, thanks"] {
            assert!(!asks_to_edit(m), "{m}");
            assert!(!continues_coding(m), "{m}");
        }
        assert_eq!(strip_greeting("history of rome"), "history of rome");
    }

    #[test]
    fn bosun_review_questions_naming_a_file_do_not_ask_to_edit() {
        for m in [
            "What does index.html do?",
            "what does index.html do?",
            "can you explain index.html?",
            "don't change index.html",
            "hi",
        ] {
            assert!(!may_ask_to_edit(m), "{m}");
        }
        for m in [
            "tweak index.html please",
            "make index.html blue",
            "Hi, update index.html",
        ] {
            assert!(may_ask_to_edit(m), "{m}");
        }
    }

    #[test]
    fn bosun_review_coding_before_a_workspace_switch_is_not_a_follow_up() {
        let d = tempfile::tempdir().unwrap();
        let iso = d.path().join("isolated");
        let project = d.path().join("project");
        std::fs::create_dir_all(&iso).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let trace = vec![serde_json::json!({"type": "workflow.start", "run": "run_1"})];
        let coded = iso.display().to_string();
        // Same folder: a follow-up.
        assert!(had_coding_run(&trace, Some(&coded), Some(&iso)));
        // Attached a project since: coding in the isolated folder doesn't carry over.
        assert!(!had_coding_run(&trace, Some(&coded), Some(&project)));
        // Coding from before the folder was recorded still counts.
        assert!(had_coding_run(&trace, None, Some(&project)));
    }

    #[test]
    fn decide_in_conversation_continues_only_after_a_coding_run() {
        let cfg = base_cfg();
        let msg = "It should include tax and tip";
        let d = |prior| {
            decide_in_conversation(&cfg, msg, WorkflowOverride::Auto, true, true, prior).unwrap()
        };
        assert_eq!(d(false), Decision::Chat);
        assert_eq!(d(true), Decision::Code);
        // Greetings stay chat even after one.
        assert_eq!(
            decide_in_conversation(
                &cfg,
                "hi, how's it?",
                WorkflowOverride::Auto,
                true,
                true,
                true
            )
            .unwrap(),
            Decision::Chat
        );
        // No workspace that can take it, or tool sets that forbid it: chat.
        assert_eq!(
            decide_in_conversation(&cfg, msg, WorkflowOverride::Auto, false, true, true).unwrap(),
            Decision::Chat
        );
        assert_eq!(
            decide_in_conversation(&cfg, msg, WorkflowOverride::Auto, true, false, true).unwrap(),
            Decision::Chat
        );
        assert_eq!(
            decide_in_conversation(&cfg, msg, WorkflowOverride::Chat, true, true, true).unwrap(),
            Decision::Chat
        );
        let trace = vec![
            serde_json::json!({"type": "run.start", "run": "run_1"}),
            serde_json::json!({"type": "workflow.start", "run": "run_1"}),
        ];
        assert!(had_coding_run(&trace, None, None));
        assert!(!had_coding_run(&trace[..1], None, None));
    }

    #[test]
    fn unclear_edits_ask_by_default_and_honour_approvals() {
        let mut cfg = base_cfg();
        assert_eq!(edit_approval_policy(&cfg), config::Policy::Ask);
        cfg.tools
            .approvals
            .insert("workflow.code".into(), "deny".into());
        assert_eq!(edit_approval_policy(&cfg), config::Policy::Deny);
        cfg.tools
            .approvals
            .insert("workflow.code".into(), "allow".into());
        assert_eq!(edit_approval_policy(&cfg), config::Policy::Allow);
    }

    use std::fs;
    use tempfile::TempDir;

    fn parse_cfg(yaml: &str) -> Config {
        serde_yaml_ng::from_str(yaml).expect("valid test config YAML")
    }

    fn base_cfg() -> Config {
        parse_cfg(
            r#"
models:
  default: local/coder
  aliases:
    local/coder:     { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
    frontier/gpt:    { via: exeat, provider: openai, model: "gpt-5" }
    frontier/grok:   { via: exeat, provider: xai, model: "grok-4" }
    frontier/gemini: { via: exeat, provider: gemini, model: "gemini-2.5-pro" }
"#,
        )
    }

    #[test]
    fn looks_like_coding_classifies_imperatives_and_rejects_questions() {
        assert!(looks_like_coding(
            "Fix the nil pointer panic in src/server.rs"
        ));
        assert!(looks_like_coding(
            "Implement a retry loop for the HTTP client"
        ));
        assert!(looks_like_coding("Add unit tests for the config parser"));
        assert!(looks_like_coding(
            "Refactor `parse_verdict` to handle bare JSON"
        ));
        assert!(looks_like_coding(
            "Update crates/planloopd/src/config.rs to support openrouter"
        ));

        // Question-only forms must be rejected.
        assert!(!looks_like_coding("What is a trait in Rust?"));
        assert!(!looks_like_coding(
            "Explain how to refactor the config parser"
        ));
        assert!(!looks_like_coding(
            "Why does clippy warn on src/workflow.rs?"
        ));
        assert!(!looks_like_coding("How does the replay validator work?"));
        assert!(!looks_like_coding(
            "Can you explain the bug in src/parser.rs?"
        ));

        // Non-coding imperatives must be rejected.
        assert!(!looks_like_coding("Write a poem about autumn"));
        assert!(!looks_like_coding("Add milk to my shopping list"));
        assert!(!looks_like_coding("Hello there!"));
        assert!(!looks_like_coding(""));
    }

    #[test]
    fn looks_like_coding_ignores_negated_phrases_and_everyday_unit() {
        // Exact issue repro prompts.
        assert!(!looks_like_coding(
            "plain text in chat only; do not create a web page, just list unit price"
        ));
        assert!(!looks_like_coding(
            "plain text in chat only; do not create a web page; list each item's unit price"
        ));

        // Contraction negation (ASCII and curly apostrophes).
        assert!(!looks_like_coding(
            "don't build a website, just summarize this receipt"
        ));
        assert!(!looks_like_coding("don’t build an app or write code"));

        // Negated coding nouns alongside a positive prose verb.
        assert!(!looks_like_coding(
            "write a plain text summary, no html file"
        ));
        assert!(!looks_like_coding(
            "write a short note in chat, no web page"
        ));

        // Coordinated negation ("or").
        assert!(!looks_like_coding("do not create a web page or write code"));
        assert!(!looks_like_coding(
            "do not create a web page or build an app"
        ));
        assert!(!looks_like_coding("write a summary, no html or css"));

        // "instead of", "without", "avoid", and "never".
        assert!(!looks_like_coding(
            "list the unit price in plain text instead of creating a script"
        ));
        assert!(!looks_like_coding(
            "write a summary instead of creating a script"
        ));
        assert!(!looks_like_coding("read the receipt without writing code"));
        assert!(!looks_like_coding("avoid creating a web page"));
        assert!(!looks_like_coding("never write code for this receipt"));

        // Negated backticked token and deep file path.
        assert!(!looks_like_coding(
            "write a short summary in chat, do not edit `config.toml`"
        ));
        assert!(!looks_like_coding(
            "write a summary, do not edit crates/planloopd/src/config.rs"
        ));

        // Everyday "unit" prose stays out of coding workflow.
        assert!(!looks_like_coding("calculate the unit price and total"));
        assert!(!looks_like_coding("update the unit cost breakdown"));
        assert!(!looks_like_coding("update the unit price to $5"));
        assert!(!looks_like_coding("add the unit price for each item"));
        assert!(!looks_like_coding("change the unit of measurement"));
        assert!(!looks_like_coding("split the bill by unit price"));

        // Other negated phrasings.
        assert!(!looks_like_coding(
            "no web page please, just list the unit price"
        ));
        assert!(!looks_like_coding(
            "Please do not create any files, just tell me the unit price of each item"
        ));
        assert!(!looks_like_coding(
            "Write a plain-text summary of the receipt. Do not build a web page."
        ));
        assert!(!looks_like_coding(
            "Do not modify anything. Just list unit prices."
        ));
        assert!(!looks_like_coding(
            "Give me the totals in chat; don't write a script or create a page"
        ));
        assert!(!looks_like_coding("do not create or modify any files"));
        assert!(!looks_like_coding(
            "do not create a web page and do not write code"
        ));
        // "and" joins a following instruction, as before this fix.
        assert!(looks_like_coding("do not create a web page and write code"));
        assert!(!looks_like_coding("write a summary, no code"));
        assert!(!looks_like_coding(
            "write a plain text summary, no web page needed"
        ));
        assert!(!looks_like_coding("write a summary, no script necessary"));
        assert!(!looks_like_coding(
            "write a summary, do not edit: src/config.rs"
        ));
        assert!(!looks_like_coding(
            "write a summary, do not create: a web page"
        ));
        assert!(!looks_like_coding(
            "write a plain text summary rather than creating a web page"
        ));
        assert!(!looks_like_coding(
            "dont create a web page, just list unit price"
        ));
        assert!(!looks_like_coding(
            "write a summary, do not create a web page please or a script"
        ));

        // Long negated objects joined with "and" stay negated to the end of the clause.
        assert!(!looks_like_coding(
            "write a summary and do not create a nicely formatted interactive standalone web page"
        ));
        assert!(!looks_like_coding(
            "list each item with its unit price and do not create a web page"
        ));
    }

    #[test]
    fn looks_like_coding_preserves_positive_coding_with_negations() {
        // Double-negation / reminder phrases.
        assert!(looks_like_coding("don't forget to fix the config parser"));
        assert!(looks_like_coding("do not hesitate to refactor parser.rs"));
        assert!(looks_like_coding("never fail to fix the bug"));

        // Negated clause followed by genuine coding intent.
        assert!(looks_like_coding(
            "do not break existing tests, fix the bug"
        ));
        assert!(looks_like_coding(
            "do not break existing tests and fix the bug"
        ));
        assert!(looks_like_coding("do not break tests,fix the bug"));
        assert!(looks_like_coding(
            "don't touch auth.rs; refactor workflow.rs"
        ));
        assert!(looks_like_coding("don't build an app but fix the parser"));

        // Coding clause followed by negated constraint.
        assert!(looks_like_coding("fix the bug without breaking tests"));
        assert!(looks_like_coding(
            "fix the login bug without breaking existing tests"
        ));
        assert!(looks_like_coding(
            "refactor parser.rs, don't change the API"
        ));

        // File-path detection with trailing sentence period and "unit test(s)".
        assert!(looks_like_coding(
            "Fix the nil pointer panic in src/server.rs."
        ));
        assert!(looks_like_coding("Fix parser.rs."));
        assert!(looks_like_coding("Edit config.toml."));
        assert!(looks_like_coding("Add unit tests for the config parser"));
        assert!(looks_like_coding("Write a unit test for the parser"));

        // "and <repair verb>" after a negated phrase resumes a real coding request.
        assert!(looks_like_coding("do not break tests and fix the bug"));
        assert!(looks_like_coding(
            "don't change the API and fix the parser bug"
        ));
        assert!(looks_like_coding(
            "don't change the API and implement caching"
        ));
        assert!(looks_like_coding(
            "do not break existing tests and add a retry loop"
        ));
        assert!(looks_like_coding("do not break tests and just fix the bug"));

        // Descriptive/symptom negation and suggestions are not prohibitions.
        assert!(looks_like_coding("it doesn't build, fix it"));
        assert!(looks_like_coding("I can't compile src/main.rs, fix it"));
        assert!(looks_like_coding("Fix 'no such file or directory' error"));
        assert!(looks_like_coding("Handle not found error in the API"));
        assert!(looks_like_coding("Update it to work without a config file"));
        assert!(looks_like_coding("Refactor to avoid global state"));
        assert!(looks_like_coding("edit line no 12 in parser.rs"));
        assert!(looks_like_coding(
            "I don't know why the build fails, fix it in src/main.rs"
        ));
        assert!(looks_like_coding("why not fix the bug in parser.rs"));
        assert!(looks_like_coding("why don't you fix the bug in parser.rs"));
        assert!(looks_like_coding("it doesn't compile, fix the build"));

        // Trailing "no ..." constraints keep their coding noun.
        assert!(looks_like_coding("update the README, no code changes"));
        assert!(looks_like_coding("add logging, no tests needed"));
        assert!(looks_like_coding(
            "Replace foo with bar in src/a.rs, no need to update tests"
        ));

        assert!(looks_like_coding("fix bug no 12 in parser.rs"));
        assert!(looks_like_coding("Add a --no-color flag to the cli"));

        // Other genuine coding prompts still trigger.
        assert!(looks_like_coding(
            "Build a bill-splitter web app in split/index.html for this receipt photo"
        ));
        assert!(looks_like_coding("Create index.html with a calculator"));
        assert!(looks_like_coding(
            "rename the variable `unit` in src/lib.rs"
        ));
        assert!(looks_like_coding("Can you fix the bug in parser.rs?"));
        assert!(looks_like_coding(
            "Please implement a function that parses JSON"
        ));
    }

    #[test]
    fn looks_like_coding_bosun_review_regressions_stay_coding() {
        // 1. Possessive code nouns (straight and curly apostrophes).
        assert!(looks_like_coding(
            "Fix the parser's handling of empty input"
        ));
        assert!(looks_like_coding("Refactor the function's return value"));
        assert!(looks_like_coding("Change the file's permissions"));
        assert!(looks_like_coding(
            "Fix the parser’s handling of empty input"
        ));

        // 2. Backtick spans without an alphanumeric word, and untagged fenced blocks.
        assert!(looks_like_coding("Fix `==` precedence"));
        assert!(looks_like_coding("Replace `!=` with `==`"));
        assert!(looks_like_coding("Fix `()` handling"));
        assert!(looks_like_coding("Fix this:\n```\nreturn a + b;\n```"));

        // 3. Bracketed filenames.
        assert!(looks_like_coding("Fix [id].tsx"));
        assert!(looks_like_coding("Update (main).rs"));

        // 4. Descriptive negations and constraints keep the only code noun or path.
        assert!(looks_like_coding(
            "No output is returned from src/db.rs. Please fix it."
        ));
        assert!(looks_like_coding("no tests exist for parser.rs, add some"));
        assert!(looks_like_coding("no tests exist for parser.rs; add some"));
        assert!(looks_like_coding("no tests exist for parser.rs. add some"));
        assert!(looks_like_coding(
            "No tests exist for the parser. Write them."
        ));
        assert!(looks_like_coding(
            "no error handling in parser.rs, add some"
        ));
        assert!(looks_like_coding("Don't break existing tests, fix it"));
        assert!(looks_like_coding("Don't change the API, implement caching"));
        assert!(looks_like_coding("Don't change the API but refactor it"));
        assert!(looks_like_coding("Fix why it never saves to config.toml"));
        assert!(looks_like_coding("Fix why we don't validate json"));
        assert!(looks_like_coding(
            "I don't think parser.rs handles this, fix it"
        ));
        assert!(looks_like_coding("don't be afraid to refactor parser.rs"));
        assert!(looks_like_coding(
            "Update it to return 404 instead of 500 in api.rs"
        ));
        assert!(looks_like_coding(
            "Refactor it to use iterators rather than loops in src/lib.rs"
        ));
        assert!(looks_like_coding("instead of parser.rs fix lexer.rs"));
        assert!(looks_like_coding("rather than parser.rs fix lexer.rs"));
        assert!(looks_like_coding(
            "Update the README, no code changes please"
        ));

        // 5. "without"/"avoid" followed by non-action "-ing" words.
        assert!(looks_like_coding(
            "Update it to work without string allocations in parser.rs"
        ));
        assert!(looks_like_coding(
            "Refactor to avoid routing issues in app.rs"
        ));
        assert!(looks_like_coding("Fix it to avoid crashing on empty json"));
        assert!(looks_like_coding("Refactor to avoid blocking in server.rs"));

        // 6. "unit testing".
        assert!(looks_like_coding("add unit testing"));
        assert!(looks_like_coding("implement unit testing"));
        assert!(!looks_like_coding(
            "create a recipe while testing out the new pan"
        ));
        assert!(!looks_like_coding("write a guide for testing soil pH"));
    }

    #[test]
    fn looks_like_coding_issue_92_false_positives_stay_chat() {
        // Chat-only prompts (issue #92 and review corpora) that main routes to coding but
        // must stay out of the coding workflow.
        for prompt in [
            "plain text in chat only; do not create a web page, just list unit price",
            "plain text in chat only; do not create a web page; list each item's unit price",
            "don't build a website, just summarize this receipt",
            "don’t build an app or write code",
            "write a plain text summary, no html file",
            "write a short note in chat, no web page",
            "do not create a web page or write code",
            "do not create a web page or build an app",
            "write a summary, no html or css",
            "write a summary instead of creating a script",
            "never write code for this receipt",
            "write a short summary in chat, do not edit `config.toml`",
            "write a summary, do not edit crates/planloopd/src/config.rs",
            "update the unit cost breakdown",
            "update the unit price to $5",
            "add the unit price for each item",
            "change the unit of measurement",
            "split the bill by unit price",
            "Please do not create any files, just tell me the unit price of each item",
            "Write a plain-text summary of the receipt. Do not build a web page.",
            "Do not modify anything. Just list unit prices.",
            "Give me the totals in chat; don't write a script or create a page",
            "do not create or modify any files",
            "do not create a web page and do not write code",
            "write a summary, no code",
            "write a plain text summary, no web page needed",
            "write a summary, no script necessary",
            "write a summary, do not edit: src/config.rs",
            "write a summary, do not create: a web page",
            "write a plain text summary rather than creating a web page",
            "dont create a web page, just list unit price",
            "write a summary, do not create a web page please or a script",
            "write a summary and do not create a nicely formatted interactive standalone web page",
            "list each item with its unit price and do not create a web page",
            "don't build an app or write code, just summarize these items",
            "write a plain text breakdown and update the unit price of the guacamole",
            "do not create a web page",
            "don't build an app",
            "never write code",
            "do not create any new standalone web page files, list unit price",
            "write a summary and do not create a web page",
            "do not create a webpage. list unit prices",
            "Don't write code and update the unit price",
            "Do not create an html file and write a plain text summary",
            "Write a summary. Do not create an html file and do not write code.",
            "Write a summary; do not create an html file and keep it short",
            "Write a summary, no html and css",
            "Write a summary; do not create a web page (html or css)",
            "Write a plain text summary but no html file",
            "Write a summary, please no html file",
            "Write a summary without html",
            "Do not change the API",
            "Split the bill by unit price",
            "Format the receipt as text with unit prices",
            "Just list the items in chat, don't create a file",
            "Reply in plain text only, do not build a webpage",
            "Give me a plain text list; don't generate html",
            "Do not fix parser.rs",
            "Don't fix the bug",
            "Never fix generated files",
            "Do not add tests",
            "Don't update the lock file",
            "Please do not modify config.yaml",
            "Do not delete the migration",
            "Don't rename the function",
            "plain text in chat only; do not create a web page; add the unit price for each item",
            "Update the unit price to $5 in plain text, do not create a web page",
            "Add the tip to the bill, no html file",
            "Update the budget breakdown without writing code",
            "Fix the typo in this paragraph; do not create any files",
            "write a summary and don't create a web page",
            "list each item with its unit price and don't create a web page",
            "do not create a web page and don't write code",
            "plain text in chat only please don't create a web page",
            "please also don't create a web page",
            "write a summary, but do not create a web page",
            "write a summary, but don't create a web page",
            "write a plain text summary, no code needed",
            "write a summary, no code necessary",
            "write a summary, no code required",
            "write a summary, no web page and no script",
            "write a summary with no code",
            "write a summary rather than an html file",
            "write a summary without code",
            "write a summary, avoid html",
            "write a summary instead of making a web page",
            "write a summary without rendering html",
            "write a summary instead of actually creating a web page",
            "write a summary; do not create a web page that might fail to render html",
            "write a summary; do not build a site even if you think it needs html",
            "write a summary; do not create e.g. a web page",
            "write a summary, do not output `a, b`",
            "Do not build a web page. Write a plain-text summary of the receipt.",
            "No web page please. Write a summary in chat.",
            "Do not create a web page; write a plain text summary",
            "Do not create a web page, just write plain text",
            "Do not create a web page and write a summary",
            "No html or css, just write a short note in chat",
            "Instead of creating a script, write a plain text summary",
            "plain text in chat only; do not create a web page; add the total for each item",
            "plain text in chat only; do not create a web page; add up the prices",
            "do not create a web page, just split the bill",
            "split the bill in plain text, do not create a web page",
            "format this receipt in plain text, no web page",
            "clean up this text, no web page",
            "update my grocery list in plain text, no web page",
            "write a summary, no web page and no styling",
            "write a summary, no web page and no charts",
            "write a summary, no html file and no fuss",
            "do not create a web page with no prices",
            "don't write code with no explanation",
            "write a summary instead of building a web page",
            "write a summary without building an html page",
            "write a plain text note rather than building a web page",
            "write a summary; avoid building a web page",
            "write a summary without `code`",
            "write a summary rather than `page.html`",
            "write a summary without html/css",
            "write a summary instead of an `html` file",
            "write a summary of (https://example.com/items?redirect=/prices)",
            "write a summary, do not use `a,b`",
            "write a summary, do not output `hello!`",
            "write a summary, do not write `a, b`",
            "write a summary, do not include `foo;bar`",
            "plain text in chat only please do not create a web page",
            "just summarize this receipt please do not build a web page",
            "write a summary in chat please do not create an html file",
            "plain text only just do not create a web page",
        ] {
            assert!(!looks_like_coding(prompt), "{prompt}");
        }
    }

    #[test]
    fn looks_like_coding_gemini_review_regressions_stay_coding() {
        for prompt in [
            "Avoid modifying auth.rs and fix the login bug",
            "Avoid changing the API and refactor the parser",
            "Without changing the API and fix the bug",
            "No file is generated and we need to fix it",
            "No page is cached and we need to fix it",
            "Check for empty or no files and parse them",
            "No code runs when I build the project",
            "No file is found when we parse the input",
            "No script works to validate the config",
            "No page loads when we run the test",
            "No html renders when we test it",
            "We also don't support yaml",
            "We just don't parse json yet",
            "We also never validate json",
            "They just don't handle errors in parser.rs",
            "We also do not support yaml",
            "We just do not parse json yet",
            "We also do not handle errors in parser.rs",
            "Don't we need to fix parser.rs?",
            "Don't you need to fix parser.rs?",
            "Don't break existing tests, fix the unit price calculation",
            "Refactor unit price rounding without changing the API",
            "Update the unit cost formula without modifying config.toml",
            "Don't modify src/pricing.rs, update unit prices elsewhere",
            "Don't show the list in parser.rs, remove it",
            "Don't list files in `src/`, delete them",
            "Don't explain it in code comments, just fix it",
            "From this list, fix it without changing the API",
            "Show a progress bar and update it without modifying config.toml",
            "Give me a fix without changing the API",
            "Write it without modifying config.toml",
            "Write it without changing the API",
            "Write it without removing tests",
            "Write it without editing src/lib.rs",
            "Write it instead of patching parser.rs",
            "Write it without using `unsafe`",
            "Write it without using regex",
            "Write it without returning null in parser.rs",
            "Write a README, no file changes needed",
            "Write a changelog, no script changes",
            "Write something that runs with no config file",
            "Write a check for empty or no files",
            "Write a check, no file is created",
            "Write a repro for why it hangs and never parses json",
        ] {
            assert!(looks_like_coding(prompt), "{prompt}");
        }
    }

    #[test]
    fn looks_like_coding_review_followup_edge_cases() {
        // Everyday "unit price" combined with repair verbs and negated artifacts stays chat.
        assert!(!looks_like_coding(
            "plain text in chat only; do not create a web page; add the unit price for each item"
        ));
        assert!(!looks_like_coding(
            "Update the unit price to $5 in plain text, do not create a web page"
        ));
        assert!(!looks_like_coding(
            "Don't write code and update the unit price"
        ));

        // Mid-clause "don't"/"never" after "and"/"but"/"please".
        assert!(!looks_like_coding(
            "write a summary and don't create a web page"
        ));
        assert!(!looks_like_coding(
            "list each item with its unit price and don't create a web page"
        ));
        assert!(!looks_like_coding(
            "do not create a web page and don't write code"
        ));
        assert!(!looks_like_coding(
            "plain text in chat only please don't create a web page"
        ));
        assert!(!looks_like_coding(
            "write a summary, but don't create a web page"
        ));
        assert!(!looks_like_coding(
            "write a summary, no web page and no script"
        ));
        assert!(!looks_like_coding("write a summary with no code"));
        assert!(!looks_like_coding(
            "write a summary rather than an html file"
        ));
        assert!(!looks_like_coding("write a summary without code"));
        assert!(!looks_like_coding(
            "write a summary instead of making a web page"
        ));

        // URLs with query strings are not code references (as on main).
        assert!(!looks_like_coding(
            "write a summary of https://example.com/items?redirect=/prices"
        ));

        // Coding verbs outside the repair set keep nouns from a negated clause.
        assert!(looks_like_coding("Don't break existing tests, rewrite it"));
        assert!(looks_like_coding(
            "Don't change the API, optimize the internals"
        ));
        assert!(looks_like_coding(
            "Don't delete parser.rs, rename it instead"
        ));
        assert!(looks_like_coding("Don't remove the endpoint, disable it"));
        assert!(looks_like_coding(
            "Don't modify config.toml, migrate the rest"
        ));
        assert!(looks_like_coding("Don't break the build, bump the version"));
        assert!(looks_like_coding("Rewrite it without changing the API"));
        assert!(looks_like_coding("Optimize it without changing the API"));
        assert!(looks_like_coding(
            "Clean it up without modifying config.toml"
        ));
        assert!(looks_like_coding(
            "Rename it instead of deleting src/foo.rs"
        ));
        assert!(looks_like_coding("Edit it without removing the tests"));
        assert!(looks_like_coding(
            "Replace it instead of patching parser.rs"
        ));
        assert!(looks_like_coding("No code exists yet, write it"));
        assert!(looks_like_coding(
            "No file is generated at src/out.rs, rewrite the exporter"
        ));
        assert!(looks_like_coding("No script runs on startup, enable it"));
        assert!(looks_like_coding(
            "No page renders on `/login`, handle this"
        ));
        assert!(looks_like_coding("Edit the README, no file changes needed"));

        // "-ing" nouns after avoid/without are not action gerunds.
        assert!(looks_like_coding(
            "Change it to avoid handling errors in parser.rs"
        ));
        assert!(looks_like_coding("Optimize it to avoid parsing json twice"));
        assert!(looks_like_coding(
            "Rewrite it to avoid testing flakiness in src/lib.rs"
        ));
        assert!(looks_like_coding(
            "Rewrite to avoid formatting diffs in src/lib.rs"
        ));

        // Descriptive mid-sentence "do not" and sentence ends before closing brackets.
        assert!(looks_like_coding("We also do not support yaml, enable it"));
        assert!(looks_like_coding(
            "We just do not parse json yet, rewrite it"
        ));
        assert!(looks_like_coding(
            "Don't break existing tests (see docs.) Fix parser.rs"
        ));
    }

    #[test]
    fn decide_respects_overrides_config_and_prerequisites() {
        let mut cfg = base_cfg();

        // Auto mode with coding prompt + prerequisites -> Code.
        assert_eq!(
            decide(
                &cfg,
                "Fix the bug in src/parser.rs",
                WorkflowOverride::Auto,
                true,
                true
            ),
            Ok(Decision::Code)
        );
        // Auto mode with question -> Chat.
        assert_eq!(
            decide(
                &cfg,
                "What is a mutex in Rust?",
                WorkflowOverride::Auto,
                true,
                true
            ),
            Ok(Decision::Chat)
        );
        // Missing git project in auto -> Chat.
        assert_eq!(
            decide(
                &cfg,
                "Fix the bug in src/parser.rs",
                WorkflowOverride::Auto,
                false,
                true
            ),
            Ok(Decision::Chat)
        );
        // Disallowed toolsets in auto -> Chat.
        assert_eq!(
            decide(
                &cfg,
                "Fix the bug in src/parser.rs",
                WorkflowOverride::Auto,
                true,
                false
            ),
            Ok(Decision::Chat)
        );

        // Explicit Chat override always returns Chat.
        cfg.workflows.coding.enabled = WorkflowEnabled::Always;
        assert_eq!(
            decide(
                &cfg,
                "Fix the bug in src/parser.rs",
                WorkflowOverride::Chat,
                true,
                true
            ),
            Ok(Decision::Chat)
        );
        // Always mode routes even non-coding messages when prerequisites hold.
        assert_eq!(
            decide(&cfg, "hello", WorkflowOverride::Auto, true, true),
            Ok(Decision::Code)
        );

        // Never mode disables auto routing, but explicit Code override checks prerequisites.
        cfg.workflows.coding.enabled = WorkflowEnabled::Never;
        assert_eq!(
            decide(
                &cfg,
                "Fix the bug in src/parser.rs",
                WorkflowOverride::Auto,
                true,
                true
            ),
            Ok(Decision::Chat)
        );
        assert_eq!(
            decide(&cfg, "hello", WorkflowOverride::Code, true, true),
            Ok(Decision::Code)
        );
        assert_eq!(
            decide(&cfg, "hello", WorkflowOverride::Code, false, true),
            Err(WorkflowDecisionError::NoGitProject)
        );
        assert_eq!(
            decide(&cfg, "hello", WorkflowOverride::Code, true, false),
            Err(WorkflowDecisionError::ToolsetsDisallowCoding)
        );
    }

    #[test]
    fn model_family_covers_all_providers_and_unknown_semantics() {
        assert_eq!(
            model_family("anthropic/claude-sonnet-4-5", None),
            Family::Anthropic
        );
        assert_eq!(model_family("agent/claude", None), Family::Anthropic);
        assert_eq!(
            model_family("openrouter/anthropic/claude-opus-4-5", None),
            Family::Anthropic
        );

        assert_eq!(model_family("openai/gpt-5", None), Family::OpenAi);
        assert_eq!(model_family("agent/codex", None), Family::OpenAi);
        assert_eq!(
            model_family("openrouter/openai/o4-mini", None),
            Family::OpenAi
        );

        assert_eq!(model_family("xai/grok-4", None), Family::Xai);
        assert_eq!(model_family("agent/grok", None), Family::Xai);

        assert_eq!(model_family("gemini/gemini-2.5-pro", None), Family::Google);
        assert_eq!(model_family("agent/agy", None), Family::Google);
        assert_eq!(
            model_family("openrouter/google/gemini-2.5-flash", None),
            Family::Google
        );
        assert_eq!(model_family("frontier/gemini", None), Family::Google);

        assert_eq!(
            model_family("openrouter/deepseek/deepseek-v4-pro-0813", None),
            Family::DeepSeek
        );
        assert_eq!(
            model_family("openrouter/minimax/minimax-m4", None),
            Family::MiniMax
        );
        assert_eq!(model_family("openrouter/z-ai/glm-5.3", None), Family::ZAi);
        assert_eq!(
            model_family("openrouter/qwen/qwen3-coder", None),
            Family::Qwen
        );
        assert_eq!(
            model_family("openrouter/cohere/command-a", None),
            Family::Custom("cohere".to_string())
        );

        // Local and configured aliases inspect resolved_model.
        assert_eq!(
            model_family("local/coder", Some("qwen2.5-coder:7b")),
            Family::Qwen
        );
        assert_eq!(
            model_family("local/llama", Some("llama3.3:70b")),
            Family::Meta
        );
        assert_eq!(
            model_family("local/gemma", Some("gemma3:12b")),
            Family::Google
        );
        assert_eq!(model_family("local/glm", Some("glm-4.5")), Family::ZAi);
        assert_eq!(
            model_family("local/mistral", Some("mistral-small3.2")),
            Family::Mistral
        );
        assert_eq!(
            model_family("local/ds", Some("deepseek-r1")),
            Family::DeepSeek
        );
        assert_eq!(
            model_family("local/mm", Some("minimax-m4")),
            Family::MiniMax
        );
        assert_eq!(model_family("frontier/o3", Some("o3-mini")), Family::OpenAi);
        assert_eq!(
            model_family("local/mystery", Some("ollama-custom")),
            Family::Unknown
        );
        assert_eq!(model_family("local/mystery", None), Family::Unknown);

        // Unknown is never proven different.
        assert!(Family::Anthropic.is_different_from(&Family::Google));
        assert!(!Family::Anthropic.is_different_from(&Family::Anthropic));
        assert!(!Family::Unknown.is_different_from(&Family::Anthropic));
        assert!(!Family::Anthropic.is_different_from(&Family::Unknown));
        assert!(!Family::Unknown.is_different_from(&Family::Unknown));
    }

    #[test]
    fn coder_follows_the_persons_choice_and_includes_grok_build() {
        // planloop#127: Grok Build is a coder like the others, the default coding agent leads,
        // and a conversation running on a subscription agent codes with that same agent.
        let egress = vec!["openai/gpt-5-mini".to_string()];
        let all = vec![
            "claude".to_string(),
            "codex".to_string(),
            "grok".to_string(),
            "agy".to_string(),
        ];

        // Nobody picked: the built-in default leads (Claude Code), every ready agent follows.
        let cfg = base_cfg();
        let roles = select_roles(&cfg, &egress, &all).unwrap();
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(
            &roles.coder_fallbacks[..3],
            ["agent/grok", "agent/codex", "agent/agy"]
        );

        // The default coding agent picked in Kip (settings.json) leads.
        let mut picked = base_cfg();
        picked.exeat.default_agent = Some("grok".into());
        assert_eq!(
            select_roles(&picked, &egress, &all).unwrap().coder,
            "agent/grok"
        );

        // A picked default that isn't ready is skipped, never started.
        let ready = vec!["claude".to_string(), "codex".to_string()];
        assert_eq!(
            select_roles(&picked, &egress, &ready).unwrap().coder,
            "agent/claude"
        );

        // Only Grok Build is signed in: it codes, where before nothing did.
        let only_grok = vec!["grok".to_string()];
        assert_eq!(
            select_roles(&cfg, &egress, &only_grok).unwrap().coder,
            "agent/grok"
        );

        // The conversation's own subscription pick leads coding, ahead of the default.
        let conv_cfg = config_for_selected_model(&cfg, "agent/codex/gpt-6.2-astra", &all);
        assert_eq!(
            select_roles(&conv_cfg, &egress, &all).unwrap().coder,
            "agent/codex"
        );
        // ...but only when it is ready.
        let conv_cfg = config_for_selected_model(&cfg, "agent/codex/gpt-6.2-astra", &ready[..1]);
        assert_eq!(
            select_roles(&conv_cfg, &egress, &ready[..1]).unwrap().coder,
            "agent/claude"
        );
        // A non-subscription pick leaves the default coding agent in charge.
        let conv_cfg = config_for_selected_model(&cfg, "local/coder", &all);
        assert_eq!(
            select_roles(&conv_cfg, &egress, &all).unwrap().coder,
            "agent/claude"
        );
    }

    #[test]
    fn select_roles_smart_defaults_and_cross_family() {
        let cfg = base_cfg();
        let egress = vec![
            "anthropic/claude-sonnet-4-5".to_string(),
            "openai/gpt-5-mini".to_string(),
            "gemini/gemini-2.5-pro".to_string(),
            "openrouter/deepseek/deepseek-v4-pro-0813".to_string(),
            "openrouter/minimax/minimax-m4".to_string(),
        ];
        let agents = vec!["claude".to_string(), "codex".to_string()];

        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        // Planner prefers configured anthropic alias over discovered.
        assert_eq!(roles.planner, "frontier/claude");
        // Coder picks agent/claude first. #114: a chain led by a subscription agent never falls
        // back into paid OpenRouter coders on its own, only into other agents and local models.
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(roles.coder_fallbacks, vec!["agent/codex", "local/coder"]);
        // Reviewer skips anthropic (same family as agent/claude) and picks configured openai.
        assert_eq!(roles.reviewer, "frontier/gpt");
        assert!(roles.cross_family_satisfied);
        // Rereviewer picks fast cross-family candidate (openai/gpt-5-mini).
        assert_eq!(roles.rereviewer, "openai/gpt-5-mini");
    }

    #[test]
    fn select_roles_uses_gemini_as_independent_frontier_reviewer() {
        let cfg = base_cfg();
        let egress = vec![
            "anthropic/claude-sonnet-4-5".to_string(),
            "gemini/gemini-2.5-flash".to_string(),
        ];
        let agents = vec!["agent/claude".to_string()];

        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(roles.planner, "frontier/claude");
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(roles.reviewer, "frontier/gemini");
        assert!(roles.cross_family_satisfied);
        assert_eq!(roles.rereviewer, "gemini/gemini-2.5-flash");
    }

    #[test]
    fn select_roles_cross_family_prefer_vs_require() {
        let mut cfg = parse_cfg(
            r#"
models:
  default: frontier/claude
  aliases:
    frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
"#,
        );
        let egress = vec!["anthropic".to_string()];
        let agents = vec!["claude".to_string()];

        // Prefer allows same family when no other family exists.
        cfg.workflows.coding.cross_family = CrossFamily::Prefer;
        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(roles.reviewer, "frontier/claude");
        assert!(!roles.cross_family_satisfied);
        assert_eq!(roles.rereviewer, "frontier/claude");

        // Require returns CrossFamilyUnavailable.
        cfg.workflows.coding.cross_family = CrossFamily::Require;
        let err = select_roles(&cfg, &egress, &agents).unwrap_err();
        assert_eq!(
            err,
            RoleSelectError::CrossFamilyUnavailable {
                coder: "agent/claude".to_string(),
                coder_family: Family::Anthropic,
            }
        );
    }

    #[test]
    fn select_roles_openrouter_coders_and_rereviewer_does_not_match_minimax_as_mini() {
        let cfg = parse_cfg(
            r#"
models:
  default: local/coder
  aliases:
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
"#,
        );
        // Only minimax and deepseek on openrouter, plus anthropic frontier.
        let egress = vec![
            "anthropic/claude-sonnet-4-5".to_string(),
            "openrouter/minimax/minimax-m4".to_string(),
            "openrouter/deepseek/deepseek-v4-pro-0813".to_string(),
        ];

        let roles = select_roles(&cfg, &egress, &[]).unwrap();
        assert_eq!(roles.planner, "anthropic/claude-sonnet-4-5");
        // Canonical DEFAULT_OPENROUTER_CODERS order puts deepseek before minimax.
        assert_eq!(roles.coder, "openrouter/deepseek/deepseek-v4-pro-0813");
        assert_eq!(
            roles.coder_fallbacks,
            vec!["openrouter/minimax/minimax-m4", "local/coder"]
        );
        assert_eq!(roles.reviewer, "anthropic/claude-sonnet-4-5");
        assert!(roles.cross_family_satisfied);
        // minimax-m4 must NOT match "mini" keyword, so rereviewer falls back to reviewer.
        assert_eq!(roles.rereviewer, "anthropic/claude-sonnet-4-5");
    }

    #[test]
    fn select_roles_default_chain_never_crosses_from_agent_into_paid_models_114() {
        // models.default is a paid egress alias and OpenRouter coders are available.
        let mut cfg = parse_cfg(
            r#"
models:
  default: frontier/gpt
  aliases:
    frontier/gpt: { via: exeat, provider: openai, model: "gpt-5" }
"#,
        );
        let egress = vec![
            "openai".to_string(),
            "openrouter/deepseek/deepseek-v4-pro-0813".to_string(),
        ];
        let agents = vec!["claude".to_string()];
        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(roles.coder, "agent/claude");
        assert!(
            roles.coder_fallbacks.is_empty(),
            "no silent subscription -> paid fallback: {:?}",
            roles.coder_fallbacks
        );
        assert!(roles
            .coder_fallbacks
            .iter()
            .all(|c| is_unmetered_coder(&cfg, c)));

        // Without a signed-in agent the paid models still lead the default chain.
        let roles = select_roles(&cfg, &egress, &[]).unwrap();
        assert_eq!(roles.coder, "openrouter/deepseek/deepseek-v4-pro-0813");
        assert_eq!(roles.coder_fallbacks, vec!["frontier/gpt"]);

        // Listing a paid model in roles.coder opts it in as a fallback.
        cfg.workflows.coding.roles.coder = vec![
            "agent/claude".into(),
            "openrouter/deepseek/deepseek-v4-pro-0813".into(),
        ];
        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(
            roles.coder_fallbacks,
            vec!["openrouter/deepseek/deepseek-v4-pro-0813"]
        );
        assert!(is_configured_coder(
            &cfg,
            "openrouter/deepseek/deepseek-v4-pro-0813"
        ));
    }

    #[test]
    fn is_unmetered_coder_classifies_agents_local_and_paid_aliases() {
        let cfg = parse_cfg(
            r#"
models:
  default: local/coder
  aliases:
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    remote/box:  { base_url: "http://10.0.0.5:11434/v1", model: "qwen" }
    frontier/gpt: { via: exeat, provider: openai, model: "gpt-5" }
    agent/custom: { via: exeat, provider: openai, model: "gpt-5" }
"#,
        );
        assert!(is_unmetered_coder(&cfg, "agent/claude"));
        assert!(is_unmetered_coder(&cfg, "agent/claude/claude-opus-5-5"));
        assert!(is_unmetered_coder(&cfg, "agent/agy"));
        assert!(is_unmetered_coder(&cfg, "local/coder"));
        assert!(!is_unmetered_coder(&cfg, "remote/box"));
        assert!(!is_unmetered_coder(&cfg, "frontier/gpt"));
        assert!(!is_unmetered_coder(&cfg, "agent/custom"));
        assert!(!is_unmetered_coder(
            &cfg,
            "openrouter/deepseek/deepseek-v4-pro-0813"
        ));
        assert!(!is_unmetered_coder(&cfg, "agent/unknown-cli"));
    }

    #[test]
    fn select_roles_respects_explicit_role_lists() {
        let cfg = parse_cfg(
            r#"
models:
  default: local/coder
  aliases:
    local/coder:     { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
    frontier/gpt:    { via: exeat, provider: openai, model: "gpt-5" }
workflows:
  coding:
    roles:
      planner: [frontier/gpt, frontier/claude]
      coder: [agent/agy, local/coder]
      reviewer: [frontier/claude]
      rereviewer: [frontier/claude]
"#,
        );
        let egress = vec!["anthropic".to_string()];
        let roles = select_roles(&cfg, &egress, &[]).unwrap();
        // frontier/gpt is inactive, so planner falls through to frontier/claude.
        assert_eq!(roles.planner, "frontier/claude");
        // agent/agy is absent, so coder falls through to local/coder.
        assert_eq!(roles.coder, "local/coder");
        assert!(roles.coder_fallbacks.is_empty());
        assert_eq!(roles.reviewer, "frontier/claude");
        assert!(roles.cross_family_satisfied);
        assert_eq!(roles.rereviewer, "frontier/claude");
    }

    #[test]
    fn next_stage_happy_path_with_revision_and_rereview() {
        let cfg = CodingWorkflow::default();
        let s0 = WorkflowState::new(&cfg);
        assert_eq!(s0.stage, Stage::Plan);

        let Transition::Next {
            stage: Stage::Code,
            state: s1,
        } = next_stage(&s0, StageEvent::PlanComplete)
        else {
            panic!("expected Code");
        };

        let Transition::Next {
            stage: Stage::Verify,
            state: s2,
        } = next_stage(&s1, StageEvent::CodeComplete)
        else {
            panic!("expected Verify");
        };

        let Transition::Next {
            stage: Stage::Review,
            state: s3,
        } = next_stage(
            &s2,
            StageEvent::VerifyComplete {
                ok: true,
                made_progress: true,
            },
        )
        else {
            panic!("expected Review");
        };

        let Transition::Next {
            stage: Stage::Revise,
            state: s4,
        } = next_stage(
            &s3,
            StageEvent::ReviewComplete {
                approved: false,
                structural: false,
                blocker_ids: vec!["b1".into()],
                no_progress: false,
            },
        )
        else {
            panic!("expected Revise");
        };
        assert_eq!(s4.revisions, 1);

        let Transition::Next {
            stage: Stage::Verify,
            state: s5,
        } = next_stage(&s4, StageEvent::CodeComplete)
        else {
            panic!("expected Verify");
        };

        let Transition::Next {
            stage: Stage::ReReview,
            state: s6,
        } = next_stage(&s5, StageEvent::VerifySkipped)
        else {
            panic!("expected ReReview");
        };

        let Transition::End {
            status: WorkflowStatus::Approved,
            ..
        } = next_stage(
            &s6,
            StageEvent::ReviewComplete {
                approved: true,
                structural: false,
                blocker_ids: vec![],
                no_progress: false,
            },
        )
        else {
            panic!("expected Approved");
        };
    }

    #[test]
    fn next_stage_honors_limits_no_progress_structural_and_overflow() {
        let cfg = CodingWorkflow {
            max_revisions: Some(1),
            max_verify_fixes: Some(2),
            escalate: EscalatePolicy::ModelThenAsk,
            ..Default::default()
        };
        let mut s = WorkflowState::new(&cfg);
        s.stage = Stage::Code;

        // Quota overflow with fallback retries coding stage.
        assert!(matches!(
            next_stage(&s, StageEvent::CoderOverflow { has_fallback: true }),
            Transition::FallbackCoder {
                stage: Stage::Code,
                ..
            }
        ));
        // Quota overflow with no fallback asks user immediately.
        assert!(matches!(
            next_stage(
                &s,
                StageEvent::CoderOverflow {
                    has_fallback: false
                }
            ),
            Transition::Escalate {
                reason: EscalationReason::QuotaExhausted,
                action: EscalationAction::AskUser,
                ..
            }
        ));

        // Verify failure #1 -> fix attempt 1.
        s.stage = Stage::Verify;
        let Transition::Next {
            stage: Stage::Code,
            state: mut s,
        } = next_stage(
            &s,
            StageEvent::VerifyComplete {
                ok: false,
                made_progress: true,
            },
        )
        else {
            panic!("expected Code fix");
        };
        assert_eq!(s.verify_fixes, 1);

        // Verify failure #2 with no progress -> escalates model first (ModelThenAsk).
        s.stage = Stage::Verify;
        let Transition::Escalate {
            reason: EscalationReason::VerifyNoProgress,
            action:
                EscalationAction::EscalateModel {
                    retry_stage: Stage::Code,
                },
            state: mut s,
        } = next_stage(
            &s,
            StageEvent::VerifyComplete {
                ok: false,
                made_progress: false,
            },
        )
        else {
            panic!("expected VerifyNoProgress model escalation");
        };
        assert!(s.model_escalated);

        // Second escalation after model already escalated -> AskUser.
        s.stage = Stage::Review;
        assert!(matches!(
            next_stage(
                &s,
                StageEvent::ReviewComplete {
                    approved: false,
                    structural: true,
                    blocker_ids: vec!["b1".into()],
                    no_progress: false,
                }
            ),
            Transition::Escalate {
                reason: EscalationReason::Structural,
                action: EscalationAction::AskUser,
                ..
            }
        ));

        // Max revisions cap with Stop policy.
        let mut stop_state = WorkflowState::new(&CodingWorkflow {
            max_revisions: Some(1),
            escalate: EscalatePolicy::Stop,
            ..Default::default()
        });
        stop_state.stage = Stage::ReReview;
        stop_state.revisions = 1;
        assert!(matches!(
            next_stage(
                &stop_state,
                StageEvent::ReviewComplete {
                    approved: false,
                    structural: false,
                    blocker_ids: vec!["b2".into()],
                    no_progress: false,
                }
            ),
            Transition::Escalate {
                reason: EscalationReason::MaxRevisions,
                action: EscalationAction::Stop,
                ..
            }
        ));
    }

    #[test]
    fn parse_verdict_extracts_fenced_and_bare_json_and_validates_schema() {
        let fenced = r#"
Here is my verdict:
```json
{
  "verdict": "request_changes",
  "summary": "Brace inside string {ok} should parse cleanly.",
  "blockers": [
    {
      "id": "b1",
      "file": "src/lib.rs",
      "line": 12,
      "issue": "Missing guard for } token.",
      "kind": "bug",
      "structural": false
    }
  ]
}
```
Let me know once fixed.
"#;
        let v = parse_verdict(fenced).unwrap();
        assert_eq!(v.verdict, Verdict::RequestChanges);
        assert_eq!(v.blockers.len(), 1);
        assert_eq!(v.blockers[0].id, "b1");
        assert_eq!(v.blockers[0].kind, BlockerKind::Bug);

        let bare = r#"Looks good! {"verdict":"approve","summary":"Ship it.","checks":[{"id":"b1","fixed":true}]}"#;
        let v2 = parse_verdict(bare).unwrap();
        assert_eq!(v2.verdict, Verdict::Approve);
        assert_eq!(v2.checks.len(), 1);

        // Schema violation: approve with blockers.
        let bad = r#"{"verdict":"approve","summary":"Bad","blockers":[{"id":"b1","issue":"oops","kind":"bug"}]}"#;
        assert!(matches!(
            parse_verdict(bad),
            Err(VerdictParseError::SchemaViolation(_))
        ));

        // No JSON at all.
        assert_eq!(parse_verdict("LGTM!"), Err(VerdictParseError::NoJsonFound));
    }

    #[test]
    fn is_structural_flags_all_four_triggers() {
        let clean_verdict = ReviewVerdict {
            verdict: Verdict::RequestChanges,
            summary: "Small fix".into(),
            blockers: vec![Blocker {
                id: "b2".into(),
                file: Some("src/a.rs".into()),
                line: Some(10),
                issue: "Fix typo".into(),
                fix: None,
                kind: BlockerKind::Bug,
                structural: false,
            }],
            checks: vec![],
            notes: vec![],
        };
        let deliverables = vec!["src/a.rs".to_string(), "tests/".to_string()];
        let diff_files = vec!["src/a.rs".to_string(), "tests/a_test.rs".to_string()];

        // Clean revision is not structural.
        assert!(!is_structural(
            &diff_files,
            120,
            &deliverables,
            &clean_verdict,
            &["b1".to_string()]
        ));

        // > 300 changed lines.
        assert!(is_structural(
            &diff_files,
            301,
            &deliverables,
            &clean_verdict,
            &[]
        ));

        // File outside deliverables.
        let extra = vec!["src/a.rs".to_string(), "src/unexpected.rs".to_string()];
        assert!(is_structural(
            &extra,
            20,
            &deliverables,
            &clean_verdict,
            &[]
        ));

        // Repeated blocker id.
        assert!(is_structural(
            &diff_files,
            20,
            &deliverables,
            &clean_verdict,
            &["b2".to_string()]
        ));

        // Blocker explicitly marked structural.
        let mut structural_verdict = clean_verdict;
        structural_verdict.blockers[0].structural = true;
        assert!(is_structural(
            &diff_files,
            20,
            &deliverables,
            &structural_verdict,
            &[]
        ));
    }

    #[test]
    fn detect_verify_commands_covers_all_ecosystems() {
        let dir = TempDir::new().unwrap();
        assert!(detect_verify_commands(dir.path()).is_empty());

        // Makefile with test: target.
        fs::write(
            dir.path().join("Makefile"),
            "all:\n\techo hi\ntest:\n\techo ok\n",
        )
        .unwrap();
        assert_eq!(detect_verify_commands(dir.path()), vec!["make test"]);

        // pyproject.toml.
        let py = TempDir::new().unwrap();
        fs::write(py.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(detect_verify_commands(py.path()), vec!["python3 -m pytest"]);

        // go.mod.
        let go = TempDir::new().unwrap();
        fs::write(go.path().join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(
            detect_verify_commands(go.path()),
            vec!["go build ./... && go test ./..."]
        );

        // package.json with scripts.test only vs scripts.test + scripts.build.
        let js = TempDir::new().unwrap();
        fs::write(
            js.path().join("package.json"),
            r#"{"scripts":{"test":"vitest"}}"#,
        )
        .unwrap();
        assert_eq!(detect_verify_commands(js.path()), vec!["npm test"]);
        fs::write(
            js.path().join("package.json"),
            r#"{"scripts":{"build":"tsc","test":"vitest"}}"#,
        )
        .unwrap();
        assert_eq!(
            detect_verify_commands(js.path()),
            vec!["npm run build", "npm test"]
        );

        // Package.swift.
        let swift = TempDir::new().unwrap();
        fs::write(
            swift.path().join("Package.swift"),
            "// swift-tools-version:6.0\n",
        )
        .unwrap();
        assert_eq!(
            detect_verify_commands(swift.path()),
            vec!["swift build", "swift test"]
        );

        // Cargo.toml without Cargo.lock omits --locked.
        let rs = TempDir::new().unwrap();
        fs::write(rs.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        assert_eq!(
            detect_verify_commands(rs.path()),
            vec!["cargo build", "cargo test --workspace"]
        );
        // Cargo.toml with Cargo.lock passes --locked.
        fs::write(rs.path().join("Cargo.lock"), "# lockfile\n").unwrap();
        assert_eq!(
            detect_verify_commands(rs.path()),
            vec!["cargo build --locked", "cargo test --workspace --locked"]
        );
    }

    #[test]
    fn detect_verify_commands_skips_npm_placeholder_test_script() {
        let js = TempDir::new().unwrap();
        fs::write(
            js.path().join("package.json"),
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        assert!(detect_verify_commands(js.path()).is_empty());

        fs::write(
            js.path().join("package.json"),
            r#"{"scripts":{"test":"exit 1"}}"#,
        )
        .unwrap();
        assert!(detect_verify_commands(js.path()).is_empty());
    }

    #[test]
    fn select_reviewer_for_coder_rechecks_cross_family_on_coder_overflow() {
        let mut cfg = base_cfg();
        cfg.workflows.coding.cross_family = CrossFamily::Require;
        let egress = vec!["anthropic".to_string(), "openai".to_string()];
        let agents = vec!["claude".to_string(), "codex".to_string()];

        // Initial selection: agent/claude (Anthropic) -> reviewer frontier/gpt (OpenAI).
        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(roles.reviewer, "frontier/gpt");

        // Coder overflows to agent/codex (OpenAI) -> reviewer must switch to frontier/claude (Anthropic)!
        let rev = select_reviewer_for_coder(&cfg, "agent/codex", &roles.planner, &egress, &agents)
            .unwrap();
        assert_eq!(rev.reviewer, "frontier/claude");
        assert!(rev.cross_family_satisfied);

        // If only OpenAI reviewer is available and coder overflows to OpenAI, require errors out.
        let openai_only = vec!["openai".to_string()];
        let err =
            select_reviewer_for_coder(&cfg, "agent/codex", &roles.planner, &openai_only, &agents)
                .unwrap_err();
        assert_eq!(
            err,
            RoleSelectError::CrossFamilyUnavailable {
                coder: "agent/codex".to_string(),
                coder_family: Family::OpenAi,
            }
        );
    }

    #[test]
    fn parse_verdict_keeps_scanning_after_earlier_non_verdict_json() {
        let prose = r#"
I noticed an example config snippet {"a": 1} in the diff, and also:
```json
{"other": true}
```
Here is the real verdict:
{"verdict": "approve", "summary": "All checks pass after reviewing the diff."}
"#;
        let v = parse_verdict(prose).unwrap();
        assert_eq!(v.verdict, Verdict::Approve);
        assert_eq!(v.summary, "All checks pass after reviewing the diff.");
    }

    #[test]
    fn package_diff_preserves_utf8_head_slice_for_oversized_single_deliverable() {
        let diff = format!("+fn head_marker() {{}}\n+{}\n", "é".repeat(200));
        let diffs = vec![("src/lib.rs".to_string(), diff)];
        let deliverables = vec!["src/lib.rs".to_string()];

        let packaged = package_diff(
            "Deliver src/lib.rs",
            "ok",
            "1 file changed",
            &diffs,
            &deliverables,
            220,
        );
        assert!(packaged.len() <= 220, "len={}", packaged.len());
        assert!(packaged.contains("### src/lib.rs\n+fn head_marker() {}"));
        assert!(packaged.ends_with("\n[truncated]\n"));
        assert!(!packaged.contains("### src/lib.rs [truncated]"));
    }

    /// #148: the plan from a page change that failed although its checks passed.
    #[test]
    fn sentences_and_nones_in_a_plan_are_never_required_files() {
        let md = r#"
## Goal
Change the letters to green.

## Deliverables
- `index.html` — set the h1 and body text to green
- No other files.

## Required tests
- The h1 rule contains `color: green`.
- The old blue #1e63e9 no longer appears.
- grep confirms the page still has its title
- None.
- N/A
- No test files are needed.
- tests/colors.test.js - checks the colors
- `tests/page.test.js`
- Check that `index.html` stays one file

## Verify
- `grep -q green index.html`
"#;
        let parsed = parse_plan_sections(md);
        assert_eq!(parsed.deliverables, vec!["index.html"]);
        assert_eq!(
            parsed.required_tests,
            vec!["tests/colors.test.js", "tests/page.test.js", "index.html"]
        );
        let only_sentences = parse_plan_sections(
            "## Required tests\n- The h1 rule contains `color: green`.\n- The old blue #1e63e9 no longer appears.\n- none\n",
        );
        assert!(only_sentences.required_tests.is_empty());
        for not_a_path in [
            "/etc/passwd",
            "../x.js",
            "~/a.js",
            "e.g.",
            "1.5",
            "a file.js",
            "https://x.io/a.js",
        ] {
            assert!(!looks_like_relative_path(not_a_path), "{not_a_path}");
        }
        for path in [
            "tests/",
            "src/a.rs",
            ".eslintrc",
            "Makefile",
            "web/app.test.tsx",
        ] {
            assert!(looks_like_relative_path(path), "{path}");
        }
    }

    /// The receipt page's plan from a real run (17:42, Dec 22): sub-bullets describing what
    /// the test covers were taken as six missing test files, so verify could never pass.
    #[test]
    fn the_receipt_plans_test_descriptions_are_not_files() {
        let md = r#"
## Deliverables
- `index.html`: the page, with inline CSS, the receipt data and the UI wiring. It is mobile-first, so the sliders are easy to use on a phone.
- `split.js`: pure logic in a UMD wrapper, usable from both the browser (`<script src="split.js">`) and Node (`module.exports`). It exports:
  - `expandItems(rawItems)`
  - `lineShareCents(priceCents, pct)`
  - `computeShare(lines, selections, taxCents, subtotalCents, tipPct)`

## Required tests
- `tests/split.test.js` (uses `node:test` and `node:assert`). It covers:
  - expanding quantity items into individual lines (qty 2 becomes 2 lines at the unit price, and the 16 lines sum to 24000 cents);
  - a 50% share of a 12.00 appetizer being 600 cents;
  - 0% and 100% edge cases;
  - proportional tax (for example a 40.00 share gives 40/240 × 18.60 = 3.10);
  - tip calculated on the user's share of the subtotal;
  - the sum of all shares at 100% with tax equalling the 258.60 total, with no cent drift.

## Verify
```sh
node --test tests/split.test.js
node -e "const s=require('./split.js'); if(typeof s.computeShare!=='function') process.exit(1)"
grep -c 'type="range"' index.html
grep -q 'split.js' index.html
```

"#;
        let parsed = parse_plan_sections(md);
        assert_eq!(parsed.deliverables, vec!["index.html", "split.js"]);
        assert_eq!(parsed.required_tests, vec!["tests/split.test.js"]);
        assert_eq!(parsed.verify_commands.len(), 4);
    }

    #[test]
    fn parse_plan_sections_extracts_all_headings() {
        let md = r#"
## Goal
Fix parser panic.

## Deliverables
- `src/parser.rs` — guard empty input
- `tests/parser_test.rs`

## Required tests
- `tests/parser_test.rs`

## Verify
- `cargo test --workspace`

## Steps
- [ ] Add empty guard in src/parser.rs
- [ ] Add regression test in tests/parser_test.rs
"#;
        let parsed = parse_plan_sections(md);
        assert_eq!(
            parsed.deliverables,
            vec!["src/parser.rs", "tests/parser_test.rs"]
        );
        assert_eq!(parsed.required_tests, vec!["tests/parser_test.rs"]);
        assert_eq!(parsed.verify_commands, vec!["cargo test --workspace"]);
        assert_eq!(
            parsed.steps,
            vec![
                "Add empty guard in src/parser.rs",
                "Add regression test in tests/parser_test.rs"
            ]
        );
    }

    #[test]
    fn package_diff_prioritizes_deliverables_and_caps_bytes() {
        let diffs = vec![
            ("other/big.txt".to_string(), "x".repeat(400)),
            ("src/main.rs".to_string(), "+fn main() {}\n".to_string()),
            ("other/more.txt".to_string(), "y".repeat(400)),
        ];
        let deliverables = vec!["src/main.rs".to_string()];

        let packaged = package_diff(
            "Deliver src/main.rs",
            "cargo test: ok",
            "3 files changed",
            &diffs,
            &deliverables,
            260,
        );

        assert!(packaged.len() <= 260, "len={}", packaged.len());
        assert!(packaged.contains("### src/main.rs\n+fn main() {}"));
        assert!(packaged.contains("### other/big.txt [truncated]"));
        assert!(packaged.contains("### other/more.txt [truncated]"));
        // Deliverable appears before non-deliverable.
        let deliv_pos = packaged.find("### src/main.rs").unwrap();
        let other_pos = packaged.find("### other/big.txt").unwrap();
        assert!(deliv_pos < other_pos);
    }

    #[test]
    fn prompt_builders_are_non_empty_and_reference_verdict_schema() {
        assert!(planner_prompt().contains("Deliverables"));
        assert!(reviewer_prompt().contains("urn:planloop:schema:1:review-verdict"));
        assert!(rereviewer_prompt().contains("urn:planloop:schema:1:review-verdict"));
    }

    #[test]
    fn per_model_subscription_aliases_availability_and_family() {
        let cfg: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: { base_url: \"http://127.0.0.1:11434/v1\", model: qwen2.5-coder:7b }\n",
        )
        .unwrap();
        let agents = vec!["claude".to_string(), "agy".to_string()];
        // Available whenever the CLI is signed in, in either agents spelling.
        assert!(is_candidate_available(
            &cfg,
            "agent/claude/claude-sonnet-5-5",
            &[],
            &agents
        ));
        assert!(is_candidate_available(
            &cfg,
            "agent/claude",
            &[],
            &["agent/claude".to_string()]
        ));
        assert!(is_candidate_available(
            &cfg,
            "agent/agy/gemini-4-neon-high",
            &[],
            &agents
        ));
        // Not signed in.
        assert!(!is_candidate_available(
            &cfg,
            "agent/codex/gpt-6.2-astra",
            &[],
            &agents
        ));
        assert!(!is_candidate_available(
            &cfg,
            "agent/grok/grok-4.7",
            &[],
            &agents
        ));
        // Malformed per-model alias is not a subscription alias.
        assert!(!is_candidate_available(
            &cfg,
            "agent/claude/-x",
            &[],
            &agents
        ));

        assert_eq!(
            model_family("agent/claude/claude-sonnet-5-5", None),
            Family::Anthropic
        );
        assert_eq!(
            model_family("agent/codex/gpt-6.2-astra", None),
            Family::OpenAi
        );
        assert_eq!(model_family("agent/grok/grok-4.7", None), Family::Xai);
        assert_eq!(
            model_family("agent/agy/gemini-4-neon-high", None),
            Family::Google
        );
        // Antigravity running a Claude model is Anthropic's family.
        assert_eq!(
            model_family("agent/agy/claude-opus-5-5-high", None),
            Family::Anthropic
        );
        // A model id that names no family falls back to the CLI's family.
        assert_eq!(
            model_family("agent/codex/custom-model", None),
            Family::OpenAi
        );
        assert_eq!(
            family_for_alias(&cfg, "agent/claude/claude-opus-5-5"),
            Family::Anthropic
        );
    }

    #[test]
    fn select_roles_uses_per_model_subscription_coder_and_cross_family_reviewer() {
        let cfg: Config = serde_yaml_ng::from_str(
            r#"
schema: 1
models:
  default: local/m
  aliases:
    local/m: { base_url: "http://127.0.0.1:11434/v1", model: qwen2.5-coder:7b }
workflows:
  coding:
    cross_family: prefer
    roles:
      planner: [local/m]
      coder: [agent/claude/claude-sonnet-5-5, agent/codex/gpt-6.2-astra]
      reviewer: [anthropic/claude-opus-5-5, openai/gpt-5.2]
"#,
        )
        .unwrap();
        let egress = vec!["anthropic".to_string(), "openai".to_string()];
        let agents = vec!["claude".to_string()];
        let roles = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(roles.planner, "local/m");
        // Codex isn't signed in, so the per-model Claude coder is picked.
        assert_eq!(roles.coder, "agent/claude/claude-sonnet-5-5");
        // Cross-family: the reviewer comes from a different family than the coder.
        assert_eq!(roles.reviewer, "openai/gpt-5.2");

        // With Codex signed in and Claude not, the per-model Codex coder is used.
        let roles = select_roles(&cfg, &egress, &["codex".to_string()]).unwrap();
        assert_eq!(roles.coder, "agent/codex/gpt-6.2-astra");
        assert_eq!(roles.reviewer, "anthropic/claude-opus-5-5");

        // No signed-in CLI at all: the configured per-model roles are not usable.
        let err = select_roles(&cfg, &egress, &[]).unwrap_err();
        assert_eq!(err, RoleSelectError::NoAvailableCandidate { role: "coder" });
    }

    #[test]
    fn select_roles_rejects_subscription_agents_as_reviewer_and_rereviewer() {
        let cfg: Config = serde_yaml_ng::from_str(
            r#"
schema: 1
models:
  default: agent/claude
  aliases:
    local/m:
      base_url: http://127.0.0.1:11434/v1
      model: qwen2.5-coder:7b
workflows:
  coding:
    cross_family: off
    roles:
      planner: [agent/claude]
      coder: [local/m]
      reviewer: [agent/grok, agent/codex]
"#,
        )
        .unwrap();
        let agents = vec!["claude".to_string(), "codex".to_string()];
        let err = select_roles(&cfg, &[], &agents).unwrap_err();
        assert_eq!(
            err,
            RoleSelectError::NoAvailableCandidate { role: "reviewer" }
        );

        let cfg_rerev: Config = serde_yaml_ng::from_str(
            r#"
schema: 1
models:
  default: local/m
  aliases:
    local/m:
      base_url: http://127.0.0.1:11434/v1
      model: qwen2.5-coder:7b
workflows:
  coding:
    cross_family: off
    roles:
      planner: [agent/claude]
      coder: [local/m]
      reviewer: [local/m]
      rereviewer: [agent/codex]
"#,
        )
        .unwrap();
        let err2 = select_roles(&cfg_rerev, &[], &agents).unwrap_err();
        assert_eq!(
            err2,
            RoleSelectError::NoAvailableCandidate { role: "rereviewer" }
        );
    }

    #[test]
    fn select_roles_allows_agy_as_reviewer_while_rejecting_other_subscription_agents() {
        let cfg: Config = serde_yaml_ng::from_str(
            r#"
schema: 1
models:
  default: agent/agy
  aliases: {}
workflows:
  coding:
    cross_family: off
    roles:
      planner: [agent/agy/gemini-4-neon-high]
      coder: [agent/agy/gemini-4-hydrogen-high]
      reviewer: [agent/agy/gemini-4-neon-high]
      rereviewer: [agent/agy/gemini-4-neon-high]
"#,
        )
        .unwrap();
        let agents = vec!["agy".to_string()];
        let sel = select_roles(&cfg, &[], &agents).expect("all-agy roles succeed");
        assert_eq!(sel.planner, "agent/agy/gemini-4-neon-high");
        assert_eq!(sel.coder, "agent/agy/gemini-4-hydrogen-high");
        assert_eq!(sel.reviewer, "agent/agy/gemini-4-neon-high");
        assert_eq!(sel.rereviewer, "agent/agy/gemini-4-neon-high");
    }

    #[test]
    fn parse_plan_sections_ignores_prose_and_manual_checks_in_verify() {
        let md = r#"
## Goal
Build a bill splitter.

## Deliverables
- `index.html`
- `split.js`

## Required tests
- `tests/split.test.js`

## Verify
- Open index.html in a browser and check that every slider updates totals.
- A: verify that clicking a checkbox recalculates the user's share
- Manually inspect the layout on mobile screens.
- `node --test tests/*.test.js` (unit tests)
- `cargo test --workspace`

```text
Open the page and confirm it looks good.
```

```sh
# run smoke test
$ node -e "require('./split.js')"
```

## Steps
- [ ] Implement split logic
"#;
        let parsed = parse_plan_sections(md);
        assert_eq!(
            parsed.verify_commands,
            vec![
                "node --test tests/*.test.js".to_string(),
                "cargo test --workspace".to_string(),
                r#"node -e "require('./split.js')""#.to_string(),
            ]
        );
    }

    const AGY_LIVE_CFG: &str = r#"
schema: 1
models:
  default: frontier/haiku
  aliases:
    frontier/haiku:
      base_url: http://127.0.0.1:11434/v1
      model: claude-haiku
    xai/grok-4:
      base_url: http://127.0.0.1:11434/v1
      model: grok-4
    xai/grok-4-fast:
      base_url: http://127.0.0.1:11434/v1
      model: grok-4-fast
"#;

    #[test]
    fn selected_agy_model_drives_unconfigured_coding_roles_issue_85() {
        let cfg = parse_cfg(AGY_LIVE_CFG);
        let egress = vec!["xai".to_string()];
        let agents = vec!["claude".to_string(), "agy".to_string()];

        // Without the conversation's selection, the built-in defaults apply.
        let base = select_roles(&cfg, &egress, &agents).unwrap();
        assert_eq!(base.planner, "frontier/haiku");
        assert_eq!(base.coder, "agent/claude");

        for selected in ["agent/agy/gemini-4-neon-medium", "agent/agy"] {
            let role_cfg = config_for_selected_model(&cfg, selected, &agents);
            let roles = select_roles(&role_cfg, &egress, &agents).unwrap();
            assert_eq!(roles.planner, "agent/agy/gemini-4-neon-high", "{selected}");
            assert_eq!(
                roles.coder, "agent/agy/gemini-4-hydrogen-high",
                "{selected}"
            );
            assert_eq!(roles.reviewer, "agent/agy/gemini-4-neon-high", "{selected}");
            assert_eq!(
                roles.rereviewer, "agent/agy/gemini-4-neon-high",
                "{selected}"
            );
            assert!(
                roles.coder_fallbacks.is_empty(),
                "{:?}",
                roles.coder_fallbacks
            );
            assert!(
                roles.reviewer_fallbacks.is_empty(),
                "{:?}",
                roles.reviewer_fallbacks
            );

            // Re-selection after a coder fallback or escalation stays on agy too.
            let rev = select_reviewer_for_coder(
                &role_cfg,
                "agent/agy/gemini-4-neon-high",
                &roles.planner,
                &egress,
                &agents,
            )
            .unwrap();
            assert_eq!(rev.reviewer, "agent/agy/gemini-4-neon-high");
            assert_eq!(rev.rereviewer, "agent/agy/gemini-4-neon-high");
        }
    }

    #[test]
    fn selected_agy_keeps_explicit_roles_and_other_models_unchanged_issue_85() {
        let agents = vec!["claude".to_string(), "agy".to_string()];
        let egress = vec!["xai".to_string()];

        // Explicit roles win over the conversation's agy selection.
        let explicit = parse_cfg(
            r#"
schema: 1
models:
  default: frontier/haiku
  aliases:
    frontier/haiku:
      base_url: http://127.0.0.1:11434/v1
      model: claude-haiku
    local/review:
      base_url: http://127.0.0.1:11434/v1
      model: q
workflows:
  coding:
    cross_family: off
    roles:
      planner: [frontier/haiku]
      reviewer: [local/review]
"#,
        );
        let role_cfg = config_for_selected_model(&explicit, "agent/agy", &agents);
        let roles = select_roles(&role_cfg, &egress, &agents).unwrap();
        assert_eq!(roles.planner, "frontier/haiku");
        assert_eq!(roles.reviewer, "local/review");
        // The unconfigured coder still follows the conversation's agy selection.
        assert_eq!(roles.coder, "agent/agy/gemini-4-hydrogen-high");

        // A conversation that selected something other than agy keeps the defaults.
        let cfg = parse_cfg(AGY_LIVE_CFG);
        for selected in ["frontier/haiku", "xai/grok-4", "agent/codex"] {
            let role_cfg = config_for_selected_model(&cfg, selected, &agents);
            assert_eq!(
                select_roles(&role_cfg, &egress, &agents).unwrap(),
                select_roles(&cfg, &egress, &agents).unwrap(),
                "{selected}"
            );
        }

        // agy not available: unchanged.
        let no_agy = vec!["claude".to_string()];
        let role_cfg = config_for_selected_model(&cfg, "agent/agy", &no_agy);
        assert_eq!(
            select_roles(&role_cfg, &egress, &no_agy).unwrap(),
            select_roles(&cfg, &egress, &no_agy).unwrap()
        );
    }

    /// planloop#142: an xAI key that no longer works must not plan a Claude subscription's job.
    #[test]
    fn a_claude_subscription_chat_plans_codes_and_reviews_on_claude() {
        let cfg = parse_cfg(
            "schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: { base_url: \"http://127.0.0.1:11434/v1\", model: m }\n",
        );
        let egress = vec!["xai".to_string(), "xai/grok-4".to_string()];
        let agents = vec!["claude".to_string(), "codex".to_string()];
        assert_eq!(
            select_roles(&cfg, &egress, &agents).unwrap().planner,
            "xai/grok-4"
        );

        let chat = "agent/claude/claude-sonnet-5-5";
        let role_cfg = config_for_selected_model(&cfg, chat, &agents);
        let roles = select_roles(&role_cfg, &egress, &agents).unwrap();
        assert_eq!(roles.planner, chat);
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(roles.reviewer, chat);
        assert_eq!(roles.rereviewer, chat);
        assert!(roles.reviewer_fallbacks.is_empty());

        // Roles the person set stay, and a signed-out Claude changes nothing.
        let mut set = cfg.clone();
        set.workflows.coding.roles.planner = vec!["xai/grok-4".into()];
        let set = config_for_selected_model(&set, chat, &agents);
        assert_eq!(
            select_roles(&set, &egress, &agents).unwrap().planner,
            "xai/grok-4"
        );
        let codex = vec!["codex".to_string()];
        let out = config_for_selected_model(&cfg, chat, &codex);
        assert!(out.workflows.coding.roles.planner.is_empty());
    }

    /// planloop#143.
    #[test]
    fn everyday_tests_and_reminders_stay_in_chat() {
        for chat in [
            "In one sentence, why is the sky blue?",
            "Kip test: in one sentence, why is the sky blue?",
            "When is my blood test?",
            "My driving test is on Friday, any tips?",
            "Remind me tomorrow to study for my math test",
            "Add my blood test to the calendar",
            "This is just a test",
            "Remind me to fix the config file tomorrow",
            "Please remind me at 5 to update the server",
            "Set a reminder to review the build",
        ] {
            assert!(!looks_like_coding(chat), "{chat}");
        }
        for code in [
            "Add unit tests for the config parser",
            "Fix the failing test",
            "Fix the build",
            "Test the parser",
            "Build a web page",
            "Test src/config.rs",
            "Add a function that will remind me to stretch",
        ] {
            assert!(looks_like_coding(code), "{code}");
        }
    }

    #[test]
    fn selected_agy_leaves_reviewers_alone_under_cross_family_require_issue_85() {
        let cfg = parse_cfg(
            r#"
schema: 1
models:
  default: local/review
  aliases:
    local/review:
      base_url: http://127.0.0.1:11434/v1
      model: q
workflows:
  coding:
    cross_family: require
"#,
        );
        let agents = vec!["agy".to_string()];
        let role_cfg = config_for_selected_model(&cfg, "agent/agy", &agents);
        assert!(role_cfg.workflows.coding.roles.reviewer.is_empty());
        assert!(role_cfg.workflows.coding.roles.rereviewer.is_empty());
        assert_eq!(
            role_cfg.workflows.coding.roles.coder,
            vec!["agent/agy/gemini-4-hydrogen-high".to_string()]
        );
        // Reviewers stay with the cross-family rules instead of being pinned to agy.
        assert!(
            role_cfg.workflows.coding.roles.planner
                == vec!["agent/agy/gemini-4-neon-high".to_string()]
        );
    }

    #[test]
    fn agy_selection_detection_issue_85() {
        let cfg = parse_cfg(AGY_LIVE_CFG);
        assert!(is_agy_selection(&cfg, "agent/agy"));
        assert!(is_agy_selection(&cfg, "agent/agy/gemini-4-neon-medium"));
        assert!(!is_agy_selection(&cfg, "agent/claude"));
        assert!(!is_agy_selection(&cfg, "agent/agyz"));
        assert!(!is_agy_selection(&cfg, "frontier/haiku"));
    }
}

#[cfg(test)]
mod opening_tests {
    use super::*;

    #[test]
    fn the_line_for_the_person_comes_out_of_the_plan() {
        let (line, rest) =
            take_opening("For the user: I'll make the title green.\n\n## Goal\nGreen title.");
        assert_eq!(line.as_deref(), Some("I'll make the title green."));
        assert_eq!(rest, "## Goal\nGreen title.");
        // In bold, and after a word to itself.
        let (line, rest) = take_opening("Looking.\n**For the user:** Pinto el título.\n## Goal\nx");
        assert_eq!(line.as_deref(), Some("Pinto el título."));
        assert_eq!(rest, "Looking.\n## Goal\nx");
    }

    #[test]
    fn a_plan_without_the_line_stays_as_it_is() {
        for plan in [
            "## Goal\nGreen title.\n",
            "## Goal\nFor the user: a green title.",
            "é",
        ] {
            assert_eq!(take_opening(plan), (None, plan.to_string()));
        }
        assert_eq!(take_opening("For the user:\n## Goal").0, None);
    }
}
