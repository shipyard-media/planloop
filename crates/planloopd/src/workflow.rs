//! Built-in coding workflow: pure, deterministic routing, role selection, state transitions,
//! verdict parsing, structural checks, verification command detection, diff packaging, and
//! stage prompt builders.
//!
//! No daemon state, network calls, or subprocesses live here; the runner in `engine` drives
//! I/O using the decisions and transitions computed by this module.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{self, CodingWorkflow, Config, CrossFamily, EscalatePolicy, WorkflowEnabled};

/// Default ordered OpenRouter coding models used when subscription coding agents are absent
/// or exhausted.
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

/// Preferred subscription coding agent order.
const DEFAULT_AGENT_CODERS: &[&str] = &["agent/claude", "agent/codex", "agent/agy"];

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

/// Prohibitive negators. Descriptive/symptom negations ("cannot", "can't", "doesn't",
/// "isn't", ...) are deliberately excluded: "it doesn't build, fix it" or
/// "Fix 'no such file or directory' error" are genuine coding requests.
const NEGATORS: &[&str] = &["never", "don't", "dont"];

const NEGATION_CANCEL_WORDS: &[&str] = &[
    "forget",
    "hesitate",
    "fail",
    "neglect",
    "skip",
    "miss",
    // Descriptive rather than prohibitive: "I don't know why the build fails, fix it".
    "know",
    "understand",
];

/// "without"/"avoid" negate only a following gerund ("without writing code", "avoid creating").
const GERUND_NEGATORS: &[&str] = &["without", "avoid", "avoiding"];

const NEGATION_ARTICLES: &[&str] = &["a", "an", "the", "any", "some"];

const CLAUSE_RESET_WORDS: &[&str] = &[
    "but", "however", "yet", "when", "while", "then", "instead", "and",
];

fn is_clause_punct(c: char) -> bool {
    matches!(c, ',' | ';' | '!' | '?' | '(' | ')' | '[' | ']' | '—' | '–')
}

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

#[derive(Default)]
struct CodingScanState<'a> {
    has_verb: bool,
    has_noun: bool,
    has_backticks: bool,
    /// Inside a negated phrase ("do not create ...", "no web page"). A negated phrase runs to
    /// the end of its clause, so long objects ("a nicely formatted standalone web page") stay
    /// negated, and resets at clause punctuation or contrast words ("but", "then", ...).
    negated: bool,
    /// Saw "without"/"avoid"; negation starts only if the next content word is a gerund.
    pending_gerund_negator: bool,
    /// At the start of a clause (only whitespace/quotes so far), where a bare "no" prohibits.
    at_clause_start: bool,
    /// Noun/backtick signals suppressed by any negated phrase in this clause.
    neg_held_noun: bool,
    neg_held_backticks: bool,
    /// Signals from a negated phrase that "and" joined to a following instruction; restored
    /// only if that instruction has its own un-negated verb
    /// ("don't change the API and implement caching").
    and_stash_noun: bool,
    and_stash_backticks: bool,
    /// The active negation began with a bare "no" ("no code changes").
    bare_no: bool,
    /// Noun/backtick signals seen inside a bare-"no" phrase, held back until the clause ends.
    no_held_noun: bool,
    no_held_backticks: bool,
    /// Content word right after the bare "no" (articles skipped).
    no_first_word: Option<&'a str>,
    /// Last content word of the bare-"no" phrase.
    no_last_word: Option<&'a str>,
    prev_word: Option<&'a str>,
}

impl<'a> CodingScanState<'a> {
    /// A clause-initial bare-"no" phrase is a trailing constraint, not a prohibition, only in
    /// the specific forms "no code change(s)" and "no test(s) needed/required"
    /// ("update the README, no code changes"). "no code" or "no web page needed" prohibit.
    fn no_phrase_is_constraint(&self) -> bool {
        (self.no_first_word == Some("code")
            && matches!(self.no_last_word, Some("change" | "changes" | "changed")))
            || (matches!(self.no_first_word, Some("test" | "tests"))
                && matches!(
                    self.no_last_word,
                    Some("need" | "needed" | "required" | "necessary")
                ))
    }

    /// Release signals held by a bare-"no" phrase if that phrase was a constraint.
    fn release_no_phrase(&mut self) {
        if self.bare_no && self.no_phrase_is_constraint() {
            self.has_noun |= self.no_held_noun;
            self.has_backticks |= self.no_held_backticks;
        }
        self.bare_no = false;
        self.no_held_noun = false;
        self.no_held_backticks = false;
        self.no_first_word = None;
        self.no_last_word = None;
    }

    fn reset_clause(&mut self) {
        self.release_no_phrase();
        self.neg_held_noun = false;
        self.neg_held_backticks = false;
        self.and_stash_noun = false;
        self.and_stash_backticks = false;
        self.negated = false;
        self.pending_gerund_negator = false;
        self.at_clause_start = true;
        self.prev_word = None;
    }

    fn start_negation(&mut self, bare_no: bool) {
        self.release_no_phrase();
        self.negated = true;
        self.pending_gerund_negator = false;
        self.bare_no = bare_no;
    }

    /// End negation at a contrast word without ending the clause.
    fn end_negation(&mut self, joined_by_and: bool) {
        if joined_by_and && self.negated {
            self.and_stash_noun |= self.neg_held_noun;
            self.and_stash_backticks |= self.neg_held_backticks;
        }
        self.neg_held_noun = false;
        self.neg_held_backticks = false;
        self.release_no_phrase();
        self.negated = false;
        self.pending_gerund_negator = false;
    }

    fn hold_if_bare_no(&mut self, seg: &str, words: &[&'a str]) {
        if seg.contains('`') {
            self.neg_held_backticks = true;
        }
        if token_looks_like_code_ref(seg) || words.iter().any(|w| CODE_NOUNS.contains(w)) {
            self.neg_held_noun = true;
        }
        if !self.bare_no {
            return;
        }
        if seg.contains('`') {
            self.no_held_backticks = true;
        }
        if token_looks_like_code_ref(seg) || words.iter().any(|w| CODE_NOUNS.contains(w)) {
            self.no_held_noun = true;
        }
        for word in words {
            if NEGATION_ARTICLES.contains(word) || matches!(*word, "or" | "and") {
                continue;
            }
            if self.no_first_word.is_none() {
                self.no_first_word = Some(word);
            }
            self.no_last_word = Some(word);
        }
    }

    fn process_segment(&mut self, seg: &'a str) {
        let trimmed_end = seg.trim_end_matches(['`', '\'', '"']);
        // A trailing ':' introduces an object or list ("do not edit: src/config.rs"), so it
        // does not end the clause.
        let ends_clause = trimmed_end.ends_with('.');

        let words: Vec<&'a str> = seg
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '\'')
            .map(|w| w.trim_matches(|c| c == '-' || c == '\''))
            .filter(|w| !w.is_empty())
            .collect();

        if words.is_empty() {
            if ends_clause {
                self.reset_clause();
            }
            return;
        }

        if words.len() == 1 {
            self.process_single_word(seg, words[0]);
            self.prev_word = Some(words[0]);
        } else {
            self.process_compound_segment(seg, &words);
            self.prev_word = words.last().copied();
        }

        if ends_clause {
            self.reset_clause();
        }
    }

    fn process_single_word(&mut self, seg: &str, word: &'a str) {
        let clause_start = self.at_clause_start;
        self.at_clause_start = false;
        // "why not fix ...?" / "why don't you fix ..." are suggestions, not prohibitions.
        let suggestion = self.prev_word == Some("why");

        if self.pending_gerund_negator {
            self.pending_gerund_negator = false;
            if word.ends_with("ing") {
                self.start_negation(false);
                return;
            }
        }

        let prohibitive = (NEGATORS.contains(&word) && !suggestion)
            || (word == "not" && self.prev_word == Some("do"))
            // A bare "no" prohibits at the start of a clause ("..., no web page") but is a
            // label or error text elsewhere ("line no 12", "'no such file'").
            || (word == "no" && clause_start)
            || (word == "of" && self.prev_word == Some("instead"))
            || (word == "than" && self.prev_word == Some("rather"));
        if prohibitive {
            self.start_negation(word == "no");
            return;
        }
        if GERUND_NEGATORS.contains(&word) && !self.negated {
            self.pending_gerund_negator = true;
            return;
        }
        if self.negated && NEGATION_CANCEL_WORDS.contains(&word) {
            self.end_negation(false);
            return;
        }
        if CLAUSE_RESET_WORDS.contains(&word) {
            // "instead of" begins with a reset word; keep prev_word for the pair.
            self.end_negation(word == "and");
            return;
        }

        if self.negated {
            self.hold_if_bare_no(seg, &[word]);
            return;
        }

        self.record_token_signals(seg, &[word]);
        self.restore_and_stash_if_verb();
    }

    fn process_compound_segment(&mut self, seg: &str, words: &[&'a str]) {
        self.at_clause_start = false;
        self.pending_gerund_negator = false;
        if self.negated {
            self.hold_if_bare_no(seg, words);
            return;
        }
        self.record_token_signals(seg, words);
        self.restore_and_stash_if_verb();
    }

    fn restore_and_stash_if_verb(&mut self) {
        if self.has_verb && !self.negated {
            self.has_noun |= self.and_stash_noun;
            self.has_backticks |= self.and_stash_backticks;
            self.and_stash_noun = false;
            self.and_stash_backticks = false;
        }
    }

    fn record_token_signals(&mut self, seg: &str, words: &[&str]) {
        if seg.contains('`') {
            self.has_backticks = true;
        }
        if token_looks_like_code_ref(seg) {
            self.has_noun = true;
        }
        for word in words {
            if CODE_VERBS.contains(word) {
                self.has_verb = true;
            }
            if CODE_NOUNS.contains(word) {
                self.has_noun = true;
            }
        }
    }
}

/// Heuristic classifier for whether a prompt asks to change code.
///
/// Requires both an imperative code verb and a code noun (or file/code reference), and rejects
/// question-only forms such as `"what is ..."`, `"explain ..."`, or `"why does ..."`.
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

    let normalized = if lower.contains('’') {
        Cow::Owned(lower.replace('’', "'"))
    } else {
        Cow::Borrowed(lower.as_str())
    };

    let mut state = CodingScanState::default();
    for line in normalized.lines() {
        state.reset_clause();
        for raw in line.split_whitespace() {
            let mut start = 0;
            for (idx, ch) in raw.char_indices() {
                if is_clause_punct(ch) {
                    if idx > start {
                        state.process_segment(&raw[start..idx]);
                    }
                    state.reset_clause();
                    start = idx + ch.len_utf8();
                }
            }
            if start < raw.len() {
                state.process_segment(&raw[start..]);
            }
        }
    }
    // Close the final clause so a trailing bare-"no" constraint phrase is resolved.
    state.reset_clause();

    state.has_verb && (state.has_noun || state.has_backticks)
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
        // Subscription coding agents first.
        for agent in DEFAULT_AGENT_CODERS {
            if avail.is_available(cfg, agent) {
                push_unique(&mut coder_chain, &mut coder_seen, (*agent).to_string());
            }
        }
        // OpenRouter coding models in canonical order.
        for or_model in DEFAULT_OPENROUTER_CODERS {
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
        // Finally models.default if available.
        if avail.is_available(cfg, &cfg.models.default) {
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
    // Subscription coding agents with write access (claude/codex/grok) are never eligible as
    // reviewers or re-reviewers. Unmodified `agent/agy` can run strictly read-only (no
    // `--mode accept-edits`), so it is eligible when configured or when no API/local reviewer exists.
    let is_review_eligible = |c: &str| {
        let allowed = matches!(
            config::parse_subscription_model_alias(c),
            None | Some(("agy", _))
        );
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
        return vec!["python -m pytest".to_string()];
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
                if let Some(item) = strip_list_marker(raw_line) {
                    let path = clean_plan_token(item);
                    if !path.is_empty() && !path.eq_ignore_ascii_case("none") {
                        out.deliverables.push(path);
                    }
                }
            }
            Section::RequiredTests => {
                if let Some(item) = strip_list_marker(raw_line) {
                    let path = clean_plan_token(item);
                    if !path.is_empty() && !path.eq_ignore_ascii_case("none") {
                        out.required_tests.push(path);
                    }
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
- Exact relative test file paths that must be created or modified.\n\
## Verify\n\
- Exact, executable shell commands only (in backticks or a ```sh block). Never include manual browser checks or prose instructions here. For Node.js tests, pass explicit test files or globs (for example `node --test tests/*.test.js`), not a bare directory.\n\
## Steps\n\
- [ ] Ordered implementation steps.\n\
Keep the plan tightly scoped to the user's request and existing repository conventions."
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
        // Coder picks agent/claude first, with full fallback chain.
        assert_eq!(roles.coder, "agent/claude");
        assert_eq!(
            roles.coder_fallbacks,
            vec![
                "agent/codex",
                "openrouter/deepseek/deepseek-v4-pro-0813",
                "openrouter/minimax/minimax-m4",
                "local/coder",
            ]
        );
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
        assert_eq!(detect_verify_commands(py.path()), vec!["python -m pytest"]);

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
      reviewer: [agent/claude, agent/codex]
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
        for selected in [
            "agent/claude",
            "frontier/haiku",
            "xai/grok-4",
            "agent/codex",
        ] {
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
