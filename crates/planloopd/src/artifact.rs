//! Single-turn artifact fast path.
//!
//! A clearly standalone, one-off file request ("Make me a quick html file to split this
//! check", "Build a single-page HTML calculator", "Write a standalone SVG diagram of …") is
//! answered in ONE ordinary turn in the conversation's workspace, with writing allowed, instead
//! of the four-stage `plan -> code -> verify -> revise` coding workflow. That workflow is for
//! engineering work on a codebase; for a single self-contained file it only adds planner calls,
//! invented test suites and `workflow.verify` prompts.
//!
//! This module holds everything the fast path needs, so the engine only routes to it:
//! - [`looks_like_single_turn_artifact`]: the conservative, intent-only classifier;
//! - [`takes_fast_path`]: the routing rule (`workflow` override, config, workspace, toolsets);
//! - [`add_instruction`]: the focused single-artifact instruction for the turn;
//! - [`snapshot_workspace`] / [`changed_files`]: what the turn created or modified;
//! - [`write_refusal`]: a subscription agent that said it could not write;
//! - `Engine::finish_artifact_turn`: `file.change` (`root: "project"`) and `preview` events.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::{Config, WorkflowEnabled};
use crate::engine::Engine;
use crate::model::ModelError;
use crate::workflow::WorkflowOverride;

/// The focused instruction a single-artifact turn gets.
pub const SINGLE_ARTIFACT_INSTRUCTION: &str = "Create the requested standalone self-contained file directly in the workspace. Keep it self-contained (inline CSS/JS for HTML) with no test harness, package.json, build tooling, or boilerplate. After writing the file, summarize what you created and its filename.";

/// The instruction block appended to the request of a single-artifact turn.
pub fn system_instruction() -> String {
    format!(
        "[Single-file request]\n{SINGLE_ARTIFACT_INSTRUCTION}\n\
Save exactly one file in the current workspace folder with your file-writing tool (for example `index.html`, `diagram.svg` or `notes.md`) unless the request names another filename or folder. \
When the request changes a file you already made in this conversation, change that file in place instead of making a new one. \
Use any attached images (such as a receipt photo) as input. \
Refer to the file by its name or workspace-relative path, never a file:// link.\n\
[/Single-file request]"
    )
}

/// Appends [`system_instruction`] to the latest user message of a turn's history (a text part
/// is added when the message carries images, so attachments reach the model unchanged). The
/// trace keeps the person's own words; only the turn's prompt carries the instruction.
pub fn add_instruction(history: &mut Vec<Value>) {
    add_note(history, &system_instruction());
}

/// Appends a note to the latest user message of a turn's history.
pub fn add_note(history: &mut Vec<Value>, note: &str) {
    let Some(last) = history.iter_mut().rev().find(|m| m["role"] == "user") else {
        history.push(json!({"role": "user", "content": note}));
        return;
    };
    match &mut last["content"] {
        Value::String(s) => {
            if !s.trim().is_empty() {
                s.push_str("\n\n");
            }
            s.push_str(note);
        }
        Value::Array(parts) => parts.push(json!({"type": "text", "text": note})),
        other => *other = json!(note),
    }
}

/// Whether a message takes the single-turn artifact fast path: `workflow: auto` (an explicit
/// `code` always runs the full coding workflow, `chat` always stays in chat), the coding
/// workflow is not turned off, `workflows.coding.single_turn_artifacts` is on (default), the
/// conversation has a workspace the coding workflow could use and tool sets that allow writing,
/// and the request is a clearly standalone single-file artifact.
pub fn takes_fast_path(
    cfg: &Config,
    workflow: WorkflowOverride,
    has_git_project: bool,
    toolsets_allow_coding: bool,
    content: &str,
) -> bool {
    workflow == WorkflowOverride::Auto
        && cfg.workflows.coding.enabled != WorkflowEnabled::Never
        && cfg.workflows.coding.single_turn_artifacts()
        && has_git_project
        && toolsets_allow_coding
        && looks_like_single_turn_artifact(content)
}

/// Whether a message is a small, clear change to a page Kip made in this conversation's own
/// folder, which takes the same one-turn path as making it did (planloop#149): "Change the
/// letters to green." doesn't need a plan, a review, or a question first. Only in the
/// conversation's own (isolated) folder, only after a page was shown there, and only for a
/// short request that is clearly an edit. Shared and attached projects keep the full workflow
/// and keep asking.
pub fn edits_own_page(
    cfg: &Config,
    workflow: WorkflowOverride,
    own_folder: bool,
    has_git_project: bool,
    toolsets_allow_coding: bool,
    content: &str,
    trace: &[Value],
) -> bool {
    workflow == WorkflowOverride::Auto
        && cfg.workflows.coding.enabled != WorkflowEnabled::Never
        && cfg.workflows.coding.single_turn_artifacts()
        && own_folder
        && has_git_project
        && toolsets_allow_coding
        && content.chars().count() <= MAX_PAGE_EDIT_CHARS
        && crate::workflow::asks_to_edit(content)
        && !names_bigger_work(content)
        && made_a_page(trace)
}

/// The starting route for a message (receipt test, Dec 22): in a conversation's own folder,
/// with no existing project, a request to make or change something is one ordinary turn that
/// may write files there, never the four-stage coding workflow because of a word list ("Make
/// me a quick page …" and "Make me a quick age to mail page …" went to it). The workflow still
/// starts when the person asks for it (`workflow: code`) or the conversation works in an
/// existing project. This is the default until a decision step picks the route.
#[allow(clippy::too_many_arguments)]
pub fn takes_one_turn(
    cfg: &Config,
    workflow: WorkflowOverride,
    own_folder: bool,
    has_git_project: bool,
    toolsets_allow_coding: bool,
    content: &str,
    trace: &[Value],
    prior_coding: bool,
) -> bool {
    if takes_fast_path(
        cfg,
        workflow,
        has_git_project,
        toolsets_allow_coding,
        content,
    ) || edits_own_page(
        cfg,
        workflow,
        own_folder,
        has_git_project,
        toolsets_allow_coding,
        content,
        trace,
    ) {
        return true;
    }
    workflow == WorkflowOverride::Auto
        && cfg.workflows.coding.enabled != WorkflowEnabled::Never
        && cfg.workflows.coding.single_turn_artifacts()
        && own_folder
        && has_git_project
        && toolsets_allow_coding
        // Asked for tests, a server, packages, or work on a source file: a software build.
        && !names_bigger_work(content)
        && !names_source_file(content)
        // A page, app, site or file is named: anything else is answered in the chat, which
        // writes a file only when plainly asked ("Make me a grocery list" is words).
        && names_made_thing(content)
        && (matches!(
            crate::workflow::decide_in_conversation(
                cfg,
                content,
                workflow,
                has_git_project,
                toolsets_allow_coding,
                prior_coding,
            ),
            Ok(crate::workflow::Decision::Code)
        ) || crate::workflow::asks_to_edit(content)
            || asks_to_make_something_small(content))
}

/// In a conversation's own folder, a message the word lists take for coding but that names
/// no page, app, site or file, no tests or bigger work and no source file is answered in the
/// chat ("Fix the grammar in this sentence: …"), never by the coding workflow.
///
/// Once the chat has made something (a page, or an earlier coding run), a follow-up may be a
/// change to it ("It should include tax and tip"): then the usual follow-up routing decides.
pub fn keeps_to_chat(
    workflow: WorkflowOverride,
    own_folder: bool,
    content: &str,
    made_something: bool,
) -> bool {
    workflow == WorkflowOverride::Auto
        && own_folder
        && !made_something
        && !names_bigger_work(content)
        && !names_source_file(content)
        && !names_made_thing(content)
}

/// Things a person names when they want a page or file made, not words in the chat.
const MADE_THINGS: &[&str] = &[
    "page", "pages", "webpage", "web-page", "html", "app", "apps", "site", "website", "file",
    "files",
];

/// The message names a page, app, site or file to make ("… a quick age to mail page …").
fn names_made_thing(content: &str) -> bool {
    content
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .any(|w| MADE_THINGS.contains(&w))
}

/// A source file by name ("src/parser.rs", "split.js"): work on code, not a one-off.
pub(crate) fn names_source_file(content: &str) -> bool {
    content
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`' | '"' | '\''))
        .map(|w| w.trim_end_matches(['.', ':', '!', '?']))
        .any(|w| {
            w.starts_with("src/")
                || w.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty() && CODE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
                })
        })
}

/// Small things a person asks to have made, which a page in one file can be.
const SMALL_THINGS: &[&str] = &[
    "page",
    "pages",
    "webpage",
    "site",
    "website",
    "html",
    "app",
    "tool",
    "calculator",
    "site",
    "website",
    "game",
    "tracker",
    "widget",
    "form",
    "dashboard",
    "timer",
    "quiz",
    "generator",
    "splitter",
    "converter",
    "planner",
    "list",
    "checklist",
];

/// "Make me a quick app to split this bill": a creation verb near the start and something
/// small to make. Only used in a conversation's own folder.
fn asks_to_make_something_small(content: &str) -> bool {
    let lower = content.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let verb_at = words
        .iter()
        .take(4)
        .position(|w| CREATION_VERBS.contains(w));
    let Some(at) = verb_at else {
        return false;
    };
    let after = &words[at + 1..];
    // Something small to make, or what it's for: "… to split this bill", "… that lets me pick".
    after.iter().take(8).any(|w| SMALL_THINGS.contains(w))
        || after.windows(2).any(|p| {
            (p[0] == "to" && PURPOSES.contains(&p[1]))
                || matches!(
                    (p[0], p[1]),
                    ("lets", "me") | ("let", "me") | ("lets", "us") | ("i", "can") | ("we", "can")
                )
        })
}

/// What a small thing someone asks for is for: "a quick page to split this bill".
const PURPOSES: &[&str] = &[
    "split",
    "track",
    "calculate",
    "convert",
    "plan",
    "compare",
    "count",
    "sort",
    "pick",
    "choose",
    "share",
    "check",
    "tally",
    "total",
    "divide",
    "log",
    "record",
    "schedule",
];

/// Longer change requests are specifications, and keep the full coding workflow.
const MAX_PAGE_EDIT_CHARS: usize = 280;

/// Words that turn a page change into a project: these keep the full workflow.
const BIGGER_WORK: &[&str] = &[
    "test",
    "tests",
    "backend",
    "server",
    "database",
    "api",
    "framework",
    "package",
    "packages",
    "deploy",
    "refactor",
    "repo",
    "repository",
    "npm",
    "install",
    "typescript",
    "react",
    "build",
];

pub(crate) fn names_bigger_work(content: &str) -> bool {
    let lower = content.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        // "Build me a countdown page" asks to make something; "the build" is the work.
        BIGGER_WORK.contains(w) && !(*w == "build" && i < 3)
    })
}

/// The chat's folder already holds files of the person's or Kip's (anything but hidden ones
/// such as `.kip` and `.git`): a message about one keeps the usual routing.
pub fn folder_has_files(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|e| !e.file_name().to_string_lossy().starts_with('.'))
    })
}

/// Kip showed a page it made in this conversation (a `preview` of an HTML or SVG file).
pub fn made_a_page(trace: &[Value]) -> bool {
    trace.iter().any(|e| {
        e["type"] == "preview"
            && e["path"].as_str().is_some_and(|p| {
                let p = p.to_ascii_lowercase();
                p.ends_with(".html") || p.ends_with(".htm") || p.ends_with(".svg")
            })
    })
}

// ---------- classifier ----------

/// Longer requests are specifications, not quick one-off files.
const MAX_REQUEST_CHARS: usize = 2000;

/// Imperative verbs that ask for something new to be made.
const CREATION_VERBS: &[&str] = &[
    "make", "build", "create", "write", "generate", "draft", "design", "code", "produce", "craft",
    "prepare", "whip", "mock", "give", "put", "throw",
];

/// Creation verbs in other forms: negated ("without writing", "avoid creating") they still
/// govern the artifact.
const CREATION_FORMS: &[&str] = &[
    "making",
    "building",
    "creating",
    "writing",
    "generating",
    "drafting",
    "designing",
    "coding",
    "producing",
    "made",
    "built",
    "created",
    "written",
    "generated",
];

/// Nouns that follow "build" when it is not a verb ("no build step").
const BUILD_NOUN_FOLLOWERS: &[&str] = &[
    "tool",
    "tools",
    "tooling",
    "step",
    "steps",
    "system",
    "process",
    "setup",
    "pipeline",
    "config",
    "chain",
    "toolchain",
];

/// File formats a single self-contained artifact comes in.
const FORMATS: &[&str] = &["html", "htm", "svg", "markdown", "md", "css", "webpage"];
/// Filenames of those formats ("index.html", "notes.md") name a single file too.
const FORMAT_EXTENSIONS: &[&str] = &[".html", ".htm", ".svg", ".md", ".markdown", ".css"];

/// Words that say the result is one self-contained file.
const SINGLE_MARKERS: &[&str] = &[
    "standalone",
    "stand-alone",
    "self-contained",
    "single-page",
    "single-file",
];
const SINGLE_PHRASES: &[&[&str]] = &[
    &["self", "contained"],
    &["single", "page"],
    &["single", "file"],
    &["web", "page"],
];

/// Markdown is also how chat replies are written ("a summary in markdown"): it names a file only
/// together with one of these (or a `.md` filename, or "standalone").
const MARKDOWN_CONTAINERS: &[&str] = &["file", "document", "doc", "readme", "page"];

/// What a single artifact is: a file, a page, or a small tool or picture in one.
const CONTAINERS: &[&str] = &[
    "file",
    "page",
    "webpage",
    "document",
    "doc",
    "diagram",
    "chart",
    "graph",
    "graphic",
    "illustration",
    "icon",
    "logo",
    "image",
    "drawing",
    "poster",
    "flyer",
    "card",
    "invitation",
    "invite",
    "resume",
    "cv",
    "report",
    "readme",
    "checklist",
    "cheatsheet",
    "cheat-sheet",
    "guide",
    "template",
    "form",
    "calculator",
    "splitter",
    "converter",
    "tracker",
    "timer",
    "stopwatch",
    "countdown",
    "clock",
    "game",
    "quiz",
    "tool",
    "app",
    "widget",
    "dashboard",
    "viewer",
    "visualizer",
    "visualization",
    "visualisation",
    "animation",
    "generator",
    "planner",
    "menu",
    "slideshow",
    "gallery",
    "portfolio",
    "landing",
    "site",
    "website",
    "demo",
    "prototype",
    "mockup",
    "playground",
    "counter",
    "editor",
    "board",
    "map",
    "presentation",
    "slides",
    "banner",
    "badge",
];

/// Engineering work on a codebase, repositories and multi-file stacks: never the fast path.
const EXCLUDED_WORDS: &[&str] = &[
    // Changing or checking existing code.
    "fix",
    "fixes",
    "fixing",
    "bug",
    "bugs",
    "bugfix",
    "debug",
    "debugging",
    "refactor",
    "refactoring",
    "migrate",
    "migrating",
    "migration",
    "optimize",
    "optimise",
    "optimizing",
    "optimising",
    "regression",
    "crash",
    "crashes",
    "traceback",
    "stacktrace",
    "existing",
    "codebase",
    "repo",
    "repos",
    "repository",
    "monorepo",
    // Tests, CI and linting.
    "tests",
    "testing",
    "unittest",
    "pytest",
    "jest",
    "vitest",
    "mocha",
    "cypress",
    "playwright",
    "ci",
    "lint",
    "linting",
    "linter",
    "clippy",
    "eslint",
    "prettier",
    "benchmark",
    "benchmarks",
    // Toolchains and package managers.
    "cargo",
    "rustc",
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "pip",
    "poetry",
    "makefile",
    "dockerfile",
    "docker",
    "kubernetes",
    "k8s",
    "terraform",
    "install",
    "dependency",
    "dependencies",
    "scaffold",
    "scaffolding",
    "boilerplate",
    // Git and pull requests.
    "git",
    "github",
    "gitlab",
    "commit",
    "commits",
    "rebase",
    "pr",
    "prs",
    "deploy",
    "deploying",
    "deployment",
    // Backends, APIs and databases.
    "backend",
    "back-end",
    "server",
    "servers",
    "endpoint",
    "endpoints",
    "database",
    "databases",
    "db",
    "sql",
    "postgres",
    "postgresql",
    "mysql",
    "sqlite",
    "mongodb",
    "mongo",
    "redis",
    "graphql",
    "orm",
    "oauth",
    "microservice",
    "microservices",
    // Frameworks and multi-file stacks.
    "react",
    "next.js",
    "nextjs",
    "vue",
    "vue.js",
    "nuxt",
    "svelte",
    "sveltekit",
    "angular",
    "express",
    "express.js",
    "django",
    "flask",
    "fastapi",
    "rails",
    "laravel",
    "spring",
    "tailwind",
    "tailwindcss",
    "vite",
    "webpack",
    "rollup",
    "esbuild",
    "parcel",
    "typescript",
    "node.js",
    "nodejs",
    "deno",
    "electron",
    "framework",
    "frameworks",
    "full-stack",
    "fullstack",
    "multi-file",
    "multi-page",
    "multipage",
    "files",
    "pages",
    "sdk",
    "cli",
    "terminal",
    "python",
    "rust",
    "golang",
    "java",
    "kotlin",
    "php",
    "c++",
    "c#",
    "csharp",
    "swiftui",
    "xcode",
    "ios",
    "android",
];

/// Multi-word forms of the same.
const EXCLUDED_PHRASES: &[&[&str]] = &[
    &["unit", "test"],
    &["integration", "test"],
    &["e2e", "test"],
    &["end-to-end", "test"],
    &["test", "suite"],
    &["test", "harness"],
    &["test", "case"],
    &["test", "cases"],
    &["test", "coverage"],
    &["go", "test"],
    &["pull", "request"],
    &["merge", "request"],
    &["feature", "branch"],
    &["new", "branch"],
    &["this", "branch"],
    &["the", "branch"],
    &["main", "branch"],
    &["rest", "api"],
    &["an", "api"],
    &["the", "api"],
    &["api", "server"],
    &["api", "endpoint"],
    &["command", "line"],
    &["mobile", "app"],
    &["node", "app"],
    &["node", "server"],
    &["node", "script"],
    &["multiple", "files"],
    &["multiple", "pages"],
    &["several", "files"],
    &["separate", "files"],
    &["separate", "pages"],
    &["the", "project"],
    &["this", "project"],
    &["our", "project"],
    &["my", "project"],
    &["the", "app"],
    &["this", "app"],
    &["our", "app"],
    &["my", "app"],
    &["the", "site"],
    &["our", "site"],
    &["my", "site"],
    &["the", "website"],
    &["our", "website"],
    &["my", "website"],
];

/// Source-code and project-file extensions: a request naming one is about a codebase.
const CODE_EXTENSIONS: &[&str] = &[
    "rs",
    "ts",
    "tsx",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "py",
    "go",
    "swift",
    "java",
    "kt",
    "rb",
    "php",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "cs",
    "toml",
    "yaml",
    "yml",
    "json",
    "lock",
    "sh",
    "sql",
    "gradle",
    "vue",
    "svelte",
    "xcodeproj",
    "plist",
    "ipynb",
];

/// Top-level folders of a codebase ("src/…", "crates/…").
const SOURCE_DIRS: &[&str] = &[
    "src",
    "crates",
    "lib",
    "app",
    "apps",
    "packages",
    "tests",
    "test",
    "scripts",
    "bin",
    "cmd",
    "internal",
    "pkg",
    "components",
    "public",
    "static",
    "assets",
    "docs",
    "server",
    "client",
    "frontend",
    "backend",
    "api",
];

/// Project files with no code extension.
const PROJECT_FILES: &[&str] = &[
    "makefile",
    "dockerfile",
    "gemfile",
    "procfile",
    "go.mod",
    "go.sum",
    "requirements.txt",
    "cmakelists.txt",
    "build.gradle",
];

/// Extensions of photos and documents a person attaches or mentions as input.
const ATTACHMENT_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "heic", "heif", "gif", "webp", "avif", "bmp", "tif", "tiff", "pdf",
    "txt", "csv",
];

/// Words in front of the request that don't change it ("hey", "please", "can you").
const LEAD_FILLERS: &[&str] = &[
    "hey", "hi", "hello", "yo", "ok", "okay", "so", "please", "pls", "plz", "now", "quickly",
    "just", "also", "then", "alright", "quick",
];

/// Determiners and pronouns that point at something that already exists ("make the button
/// blue", "make it an html page"): an edit, not a new artifact.
const DEFINITE: &[&str] = &[
    "the", "this", "that", "these", "those", "it", "its", "it's", "my", "our", "your", "his",
    "her", "their", "them",
];

#[derive(Debug)]
struct Word {
    text: String,
    clause: usize,
    /// The sentence the word sits in (sentences end at `.!?`, line breaks and dashes).
    sentence: usize,
}

/// Lower-cased words, with their clause and sentence, and for each sentence whether it ends
/// with `?`. Clauses end at `,;:!?`, line breaks, dashes (`—`, `–`) and a full stop that ends a
/// sentence (not the dot in `index.html`); all but `,;:` also end the sentence. `/` separates
/// words, so "HTML/CSS/Markdown" is three formats.
fn words_of(lower: &str) -> (Vec<Word>, Vec<bool>) {
    let mut out = Vec::new();
    let mut questions = vec![false];
    let mut clause = 0usize;
    let mut sentence = 0usize;
    let mut cur = String::new();
    let chars: Vec<char> = lower.chars().collect();
    let flush = |cur: &mut String, clause: usize, sentence: usize, out: &mut Vec<Word>| {
        let t = cur
            .trim_matches(|c: char| matches!(c, '.' | '\'' | '-' | '_'))
            .to_string();
        if !t.is_empty() {
            out.push(Word {
                text: t,
                clause,
                sentence,
            });
        }
        cur.clear();
    };
    for (i, &c) in chars.iter().enumerate() {
        let sentence_dot = c == '.' && chars.get(i + 1).is_none_or(|n| n.is_whitespace());
        let ends_sentence = matches!(c, '!' | '?' | '\n' | '\u{2014}' | '\u{2013}') || sentence_dot;
        if matches!(c, ',' | ';' | ':') || ends_sentence {
            flush(&mut cur, clause, sentence, &mut out);
            clause += 1;
            if ends_sentence {
                if c == '?' {
                    // "this?? Make …": a `?` after an ended sentence still belongs to it.
                    if out.last().is_some_and(|w| w.sentence == sentence) {
                        questions[sentence] = true;
                    } else if sentence > 0 {
                        questions[sentence - 1] = true;
                    }
                }
                // A sentence with words in it is over; empty ones ("?!", "...") merge.
                if out.last().is_some_and(|w| w.sentence == sentence) {
                    sentence += 1;
                    questions.push(false);
                }
            }
        } else if c.is_whitespace()
            || matches!(
                c,
                '/' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '`' | '<' | '>' | '=' | '*' | '|'
            )
        {
            flush(&mut cur, clause, sentence, &mut out);
        } else {
            cur.push(c);
        }
    }
    flush(&mut cur, clause, sentence, &mut out);
    (out, questions)
}

/// Lower-cases `s` and folds the apostrophes phones and editors type (`’`, `‘`, `ʼ`, `＇`, `′`)
/// into `'`, so "don’t" and "can’t" read as negations.
pub fn fold_apostrophes_lower(s: &str) -> String {
    s.to_lowercase().replace(
        ['\u{2019}', '\u{2018}', '\u{02BC}', '\u{FF07}', '\u{2032}'],
        "'",
    )
}

fn is_negation(w: &str) -> bool {
    matches!(
        w,
        "no" | "not"
            | "never"
            | "without"
            | "don't"
            | "dont"
            | "avoid"
            | "avoiding"
            | "skip"
            | "skipping"
            | "instead"
            | "rather"
            | "nor"
            | "neither"
            | "none"
            | "cant"
            | "wont"
            | "shouldnt"
            | "doesnt"
            | "didnt"
            | "stop"
    ) || w.ends_with("n't")
}

/// A negation within the `window` words before `at`, in the same clause.
fn negated(words: &[Word], at: usize, window: usize) -> bool {
    let clause = words[at].clause;
    words[at.saturating_sub(window)..at]
        .iter()
        .any(|w| w.clause == clause && is_negation(&w.text))
}

fn is_creation_verb(words: &[Word], i: usize) -> bool {
    let w = words[i].text.as_str();
    let next = words.get(i + 1).map(|n| n.text.as_str());
    match w {
        // "no build step" is a noun.
        "build" => !next.is_some_and(|n| BUILD_NOUN_FOLLOWERS.contains(&n)),
        "put" | "throw" => next == Some("together"),
        "mock" | "whip" => next == Some("up"),
        "give" => matches!(next, Some("me" | "us")),
        _ => CREATION_VERBS.contains(&w),
    }
}

fn is_format(w: &str) -> bool {
    FORMATS.contains(&w)
        || FORMAT_EXTENSIONS
            .iter()
            .any(|e| w.len() > e.len() && w.ends_with(e))
}

fn phrase_at(words: &[Word], i: usize, phrase: &[&str]) -> bool {
    phrase.iter().enumerate().all(|(k, p)| {
        words
            .get(i + k)
            .is_some_and(|w| w.text == *p && w.clause == words[i].clause)
    })
}

/// The creation verb the sentence starting at word `start` opens with, after greetings and
/// "please", "can you", "I need you to" and the like; "I need a …" / "I want an …" count as
/// asking for one.
fn lead_creation_verb(words: &[Word], start: usize) -> Option<usize> {
    let mut i = start;
    let at = |i: usize| words.get(i).map(|w| w.text.as_str());
    loop {
        match at(i) {
            Some(w) if LEAD_FILLERS.contains(&w) => i += 1,
            Some("can" | "could" | "would" | "will") if matches!(at(i + 1), Some("you" | "u")) => {
                i += 2
            }
            // "I need you to", "I want you to", "I'd like you to", "I would like you to".
            Some("i") | Some("i'd") | Some("id") => {
                let mut j = i + 1;
                if at(i) == Some("i") && at(j) == Some("would") {
                    j += 1;
                }
                if !matches!(at(j), Some("need" | "want" | "like")) {
                    return None;
                }
                j += 1;
                if at(j) == Some("you") && at(j + 1) == Some("to") {
                    i = j + 2;
                } else if matches!(at(j), Some("a" | "an" | "one")) {
                    // "I need a quick html file …": the need is the request.
                    return Some(j - 1);
                } else {
                    return None;
                }
            }
            Some("need" | "want") if matches!(at(i + 1), Some("a" | "an" | "one")) => {
                return Some(i);
            }
            Some("help") if at(i + 1) == Some("me") => i += 2,
            Some("let's") | Some("lets") => i += 1,
            Some("go") if at(i + 1) == Some("ahead") => {
                i += 2;
                if at(i) == Some("and") {
                    i += 1;
                }
            }
            Some(_) if is_creation_verb(words, i) => return Some(i),
            _ => return None,
        }
    }
}

/// Whether the thing the verb asks for is new ("make me a …"), not one that already exists
/// ("make the button …", "make it …").
fn object_is_new(words: &[Word], verb: usize) -> bool {
    let mut j = verb + 1;
    while words.get(j).is_some_and(|w| {
        matches!(
            w.text.as_str(),
            "me" | "us" | "up" | "together" | "out" | "please" | "quickly" | "just"
        )
    }) {
        j += 1;
    }
    let Some(obj) = words.get(j).map(|w| w.text.as_str()) else {
        return false;
    };
    // "write to index.html …" adds to a file that is there.
    if DEFINITE.contains(&obj) || matches!(obj, "to" | "into" | "onto") {
        return false;
    }
    // "make index.html responsive", "make split.html work on mobile": changes that file.
    // ("create index.html with …" names the new file.)
    if words[verb].text == "make" && names_file(obj) {
        return false;
    }
    true
}

/// A word that is a filename with an extension (`index.html`, `split.html`, `app.rs`).
fn names_file(w: &str) -> bool {
    w.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    })
}

/// Verbs that change a file that already exists.
const EDIT_VERBS: &[&str] = &[
    "update",
    "edit",
    "modify",
    "change",
    "rewrite",
    "patch",
    "tweak",
    "adjust",
    "amend",
    "overwrite",
    "replace",
    "extend",
    "append",
    "rename",
    "delete",
    "remove",
    "redo",
    "revise",
];

/// Nouns that, after "the"/"my"/"this" and an edit verb, name an existing file ("update my
/// html file"). "the page" is left out: "an html page that lets me change the page color"
/// describes the new page.
const EDITED_FILE_NOUNS: &[&str] = &[
    "file", "html", "htm", "svg", "markdown", "css", "document", "doc", "readme",
];

/// An edit verb at `i` aimed at an existing file: `update index.html`, `edit my html file`,
/// `change the html`.
fn edits_existing_file(words: &[Word], i: usize) -> bool {
    if !EDIT_VERBS.contains(&words[i].text.as_str()) {
        return false;
    }
    let clause = words[i].clause;
    let mut j = i + 1;
    let mut definite = false;
    while words.get(j).is_some_and(|w| {
        w.clause == clause
            && (DEFINITE.contains(&w.text.as_str())
                || matches!(w.text.as_str(), "existing" | "current" | "old"))
    }) {
        definite = true;
        j += 1;
    }
    let Some(target) = words.get(j).filter(|w| w.clause == clause) else {
        return false;
    };
    if names_file(&target.text) {
        return true;
    }
    definite
        && words[j..]
            .iter()
            .take(3)
            .take_while(|w| w.clause == clause)
            .any(|w| EDITED_FILE_NOUNS.contains(&w.text.as_str()))
}

/// Folders that attached photos and documents are named from (`~/Downloads/receipt.png`,
/// `/Users/me/Desktop/scan.pdf`).
const ATTACHMENT_DIRS: &[&str] = &[
    "desktop",
    "downloads",
    "documents",
    "pictures",
    "photos",
    "screenshots",
];

/// A hidden file or folder segment (`.ssh`, `.env`, `.github`); not `.`, `..` or `...`.
fn is_hidden_segment(s: &str) -> bool {
    s.len() > 1 && s.starts_with('.') && !s.starts_with("..")
}

/// A whitespace-separated token that names a file or folder of a codebase: `src/app.rs`,
/// `crates/…`, `./…`, `package.json`, `Cargo.toml`, `main.py`. Project-path signals (project
/// files, `..`, hidden folders, subfolders of `.`, absolute paths) win over the attachment
/// exemption, so `./data/users.csv`, `../secrets.txt`, `~/.ssh/notes.txt` and `/etc/notes.txt`
/// are code paths while `./receipt.png` and `~/Downloads/receipt.jpg` are input.
fn names_code_path(token: &str) -> bool {
    let trimmed = token
        .trim_start_matches(['`', '\'', '"', '(', '[', '<'])
        .trim_end_matches(['`', '\'', '"', ')', ']', '>', ',', ';', ':', '.', '!', '?']);
    if trimmed.is_empty() || trimmed.contains("://") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let t = lower.as_str();
    let segments: Vec<&str> = t.split('/').filter(|s| !s.is_empty()).collect();
    // `src/…`, `crates/…`, and the folder itself (`src/`).
    if SOURCE_DIRS.contains(&segments.first().copied().unwrap_or(""))
        && (segments.len() > 1 || t.ends_with('/'))
    {
        return true;
    }
    let last = segments.last().copied().unwrap_or("");
    // `requirements.txt`, `CMakeLists.txt`, `./Makefile`.
    if PROJECT_FILES.contains(&last) {
        return true;
    }
    // Leaving the workspace (`../secrets.txt`, `docs/../x`).
    if segments.contains(&"..") {
        return true;
    }
    // A hidden folder or file inside a path (`~/.ssh/notes.txt`, `./.env`).
    if t.contains('/') && segments.iter().any(|s| is_hidden_segment(s)) {
        return true;
    }
    // An attached photo or document named by its name or path (`Photo.jpeg`,
    // `IMG_1234.HEIC`, `./receipt.png`, `~/Downloads/receipt.png`, `.heic`) is input, not a
    // project file, but only directly in `.` / `~` or under a usual attachment folder.
    if last
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ATTACHMENT_EXTENSIONS.contains(&ext))
    {
        let dirs = &segments[..segments.len() - 1];
        let in_attachment_dir = dirs.iter().any(|d| ATTACHMENT_DIRS.contains(d));
        let input = if t.starts_with('/') {
            in_attachment_dir
        } else if t.starts_with("~/") {
            dirs == ["~"] || in_attachment_dir
        } else if t.starts_with("./") {
            dirs == ["."]
        } else {
            true
        };
        return !input;
    }
    if t.starts_with("./") || t.starts_with("../") || t.starts_with("~/") {
        return true;
    }
    // A dotfile or dot-folder (`.github`, `.env`, `.gitignore`), not an artifact extension
    // like `.html` on its own.
    if let Some(rest) = t.strip_prefix('.') {
        if !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && !FORMAT_EXTENSIONS.contains(&t)
        {
            return true;
        }
    }
    if segments.len() > 1 && t.starts_with('/') {
        return true;
    }
    segments.iter().any(|s| {
        s.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && stem
                    .chars()
                    .any(|c| c.is_ascii_alphabetic() || c == '_' || c == '-')
                && CODE_EXTENSIONS.contains(&ext)
        })
    })
}

/// Conservative, intent-only classifier for the single-turn artifact fast path.
///
/// True only for a request that clearly asks for ONE new self-contained file: it opens with a
/// creation verb whose object is new ("make me a …", "build a …", "can you write a …"), names
/// a single-file format (HTML, SVG, Markdown, CSS, a web page, `index.html`) together with what
/// it is (a file, page, calculator, diagram, …) or says it is standalone / single-page /
/// self-contained, and nothing in it points at engineering work: existing project paths
/// (`src/app.rs`, `package.json`, `./…`), fixing, debugging, refactoring, tests and CI, git and
/// pull requests, backends, APIs, databases, frameworks or multi-file apps. Questions ("how do
/// I write an html file?") and negated requests ("don't make an html file", "no html or css",
/// "without writing code") are never artifacts. Like [`crate::workflow::looks_like_coding`],
/// negations only suppress the words they govern ("no build step", "no frameworks" don't
/// stop a request). Files already in the workspace play no part: a stray `package.json` there
/// doesn't change what the person asked for.
pub fn looks_like_single_turn_artifact(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_REQUEST_CHARS {
        return false;
    }
    let lower = fold_apostrophes_lower(trimmed);
    let (words, questions) = words_of(&lower);
    // The request may follow a question or a remark ("Can you read this receipt? Make me a
    // quick html file …", "Here's Photo.jpeg — make me …"): the first sentence that opens
    // with a creation verb is the request.
    let Some(verb) = (0..words.len())
        .filter(|&i| i == 0 || words[i].sentence != words[i - 1].sentence)
        .find_map(|start| lead_creation_verb(&words, start))
    else {
        return false;
    };
    let sentence = words[verb].sentence;
    let start = words
        .iter()
        .position(|w| w.sentence == sentence)
        .unwrap_or(0);
    // "Can you build an html calculator?" is a request; "how do I write an html file?" and
    // "what is an SVG?" are questions.
    let polite = matches!(
        words.get(start).map(|w| w.text.as_str()),
        Some("can" | "could" | "would" | "will" | "please")
    ) || words
        .get(start + 1)
        .filter(|w| w.sentence == sentence)
        .is_some_and(|w| matches!(w.text.as_str(), "can" | "could" | "would" | "will"));
    let question = if start == 0 {
        crate::workflow::is_question_message(&lower)
    } else {
        // Only the request's own sentence counts; the question before it was asked aside.
        let mut text = words
            .iter()
            .filter(|w| w.sentence == sentence)
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if questions[sentence] {
            text.push('?');
        }
        crate::workflow::is_question_message(&text)
    };
    if !polite && question {
        return false;
    }
    if negated(&words, verb, 4) || !object_is_new(&words, verb) {
        return false;
    }
    if crate::coding::asks_for_new_project(trimmed) {
        return false;
    }

    // Existing codebase paths ("src/app.rs", "package.json", "./build.sh").
    let raw: Vec<&str> = lower.split_whitespace().collect();
    for (i, tok) in raw.iter().enumerate() {
        if names_code_path(tok) {
            let before = &raw[i.saturating_sub(2)..i];
            let neg = before.iter().any(|w| {
                is_negation(w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\''))
            });
            if !neg {
                return false;
            }
        }
    }

    // A format other than Markdown, Markdown, a file/page noun, "standalone" and the like.
    let mut format = false;
    let mut markdown = false;
    let mut single = false;
    let mut container = false;
    let mut md_container = false;
    for i in 0..words.len() {
        let w = words[i].text.as_str();
        let parts: Vec<&str> = if w.contains('-') {
            std::iter::once(w).chain(w.split('-')).collect()
        } else {
            vec![w]
        };
        let neg3 = negated(&words, i, 3);
        if !neg3
            && (parts.iter().any(|p| EXCLUDED_WORDS.contains(p))
                || EXCLUDED_PHRASES.iter().any(|p| phrase_at(&words, i, p)))
        {
            return false;
        }
        let neg = negated(&words, i, 4);
        // "… and update index.html", "edit my html file": a change to a file that is there.
        if !neg && edits_existing_file(&words, i) {
            return false;
        }
        // Any other creation verb ("… and don't make an html file") is checked too.
        if i != verb
            && neg
            && (CREATION_FORMS.contains(&w) || is_creation_verb(&words, i) || w == "code")
        {
            return false;
        }
        // What is asked for is in the request's sentence and after it, not in a question
        // asked before it ("Should I make an html page? Write me a summary.").
        if neg || words[i].sentence < sentence {
            continue;
        }
        if is_format(w) {
            let md =
                matches!(w, "markdown" | "md") || w.ends_with(".md") || w.ends_with(".markdown");
            if md {
                markdown = true;
            } else {
                format = true;
            }
            // `index.html` / `notes.md` is both the format and the file.
            if w.contains('.') {
                container = true;
                md_container |= md;
            }
        }
        if w == "webpage" {
            container = true;
        }
        if SINGLE_MARKERS.contains(&w) || SINGLE_PHRASES.iter().any(|p| phrase_at(&words, i, p)) {
            single = true;
            if phrase_at(&words, i, &["web", "page"]) {
                format = true;
                container = true;
            }
        }
        if CONTAINERS.contains(&w) {
            container = true;
        }
        if MARKDOWN_CONTAINERS.contains(&w) {
            md_container = true;
        }
    }
    (format && container)
        || (markdown && md_container)
        || (single && (format || markdown || container))
}

// ---------- workspace snapshot ----------

const MAX_SCAN_ENTRIES: usize = 4000;
const MAX_SCAN_DEPTH: usize = 6;
/// At most this many files are reported as one turn's work.
pub const MAX_CHANGED_FILES: usize = 20;
/// Folders a single-file turn never writes into on purpose; their churn is not its work.
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "vendor",
    "__pycache__",
    "venv",
];

/// A file modified this close to a scan may be rewritten within the same timestamp tick
/// (coarse filesystems: 1 s, FAT 2 s) without its size or times changing, so the scan also
/// hashes its content ("racy" files, as git does).
const RACY_WINDOW: Duration = Duration::from_secs(3);
/// At most this many racy files are hashed per scan, each at most this large.
const MAX_RACY_HASHES: usize = 64;
const MAX_RACY_BYTES: u64 = 8 * 1024 * 1024;

/// Fingerprint of a regular file in the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSig {
    pub len: u64,
    pub mtime_nanos: u128,
    /// Status-change time: any write moves it, and `touch -m` cannot set it back.
    pub ctime_nanos: i128,
    pub ino: u64,
}

/// The regular files under a workspace folder, and whether the scan stopped early.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub files: BTreeMap<String, FileSig>,
    /// Content hashes of the files that were modified just before the scan (see
    /// [`RACY_WINDOW`]), so a same-size rewrite within one timestamp tick is still seen.
    pub hashes: BTreeMap<String, String>,
    /// The scan reached its cap, so a file missing from `files` may still be there.
    pub truncated: bool,
    /// Folders (relative, `""` for the root) whose every entry was read before the cap: a
    /// file missing from `files` in one of them was not there, even when `truncated`.
    pub complete_dirs: HashSet<String>,
    /// Every folder seen as an entry (skipped and too-deep ones too), listed or not: a folder
    /// missing here under a complete parent did not exist.
    pub dirs: HashSet<String>,
}

/// Bounded, symlink-safe snapshot of the regular files under `root`. Hidden entries (`.git`,
/// `.env`, …), symlinks and dependency folders are skipped; at most [`MAX_SCAN_ENTRIES`]
/// entries, [`MAX_SCAN_DEPTH`] folders deep, are visited.
pub fn snapshot_workspace(root: &Path) -> WorkspaceSnapshot {
    snapshot_with(root, None)
}

/// The snapshot after a turn: also hashes every file `before` hashed, so a racy file is
/// compared by content however long the turn took.
pub fn snapshot_after(root: &Path, before: &WorkspaceSnapshot) -> WorkspaceSnapshot {
    snapshot_with(root, Some(before))
}

fn snapshot_with(root: &Path, before: Option<&WorkspaceSnapshot>) -> WorkspaceSnapshot {
    let started = SystemTime::now();
    let racy_since = started.checked_sub(RACY_WINDOW).unwrap_or(UNIX_EPOCH);
    let racy_nanos = racy_since
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let mut out = WorkspaceSnapshot::default();
    let mut racy: Vec<String> = Vec::new();
    let mut visited = 0usize;
    let mut queue: VecDeque<(PathBuf, String, usize)> =
        VecDeque::from([(root.to_path_buf(), String::new(), 0)]);
    'scan: while let Some((dir, prefix, depth)) = queue.pop_front() {
        // A folder that could not be listed is not known, so it is never marked complete.
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut complete = true;
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                complete = false;
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            visited += 1;
            if visited > MAX_SCAN_ENTRIES {
                out.truncated = true;
                break 'scan;
            }
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_dir() {
                out.dirs.insert(rel.clone());
                if !SKIP_DIRS.contains(&name) && depth < MAX_SCAN_DEPTH {
                    queue.push_back((entry.path(), rel, depth + 1));
                }
            } else if ft.is_file() {
                let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                    complete = false;
                    continue;
                };
                if !meta.file_type().is_file() {
                    // Swapped during the scan: not known either way.
                    complete = false;
                    continue;
                }
                let mtime_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let ctime_nanos = meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128;
                let recent = (mtime_nanos as i128).max(ctime_nanos) >= racy_nanos;
                let rehash = before.is_some_and(|b| b.hashes.contains_key(&rel));
                if (recent || rehash) && meta.len() <= MAX_RACY_BYTES {
                    racy.push(rel.clone());
                }
                out.files.insert(
                    rel,
                    FileSig {
                        len: meta.len(),
                        mtime_nanos,
                        ctime_nanos,
                        ino: meta.ino(),
                    },
                );
            }
        }
        // Only a listing that ran to its end (the cap breaks out above) is complete.
        if complete {
            out.complete_dirs.insert(prefix);
        }
    }
    // Files `before` hashed first, so the comparison never loses them to the cap.
    racy.sort_by_key(|r| !before.is_some_and(|b| b.hashes.contains_key(r)));
    for rel in racy.into_iter().take(MAX_RACY_HASHES) {
        if let Some(h) = file_hash(root, &rel) {
            out.hashes.insert(rel, h);
        }
    }
    out
}

pub async fn snapshot_workspace_async(root: PathBuf) -> WorkspaceSnapshot {
    tokio::task::spawn_blocking(move || snapshot_workspace(&root))
        .await
        .unwrap_or_default()
}

pub async fn snapshot_after_async(root: PathBuf, before: WorkspaceSnapshot) -> WorkspaceSnapshot {
    tokio::task::spawn_blocking(move || snapshot_after(&root, &before))
        .await
        .unwrap_or_default()
}

/// Whether a file a truncated `before` lacks was provably not there: the deepest of its
/// folders that existed before (`""` at least) was listed to its end, so either the file
/// itself or the next folder down would have been seen.
fn provably_new(before: &WorkspaceSnapshot, path: &str) -> bool {
    let mut existing = "";
    for (i, _) in path.match_indices('/') {
        if !before.dirs.contains(&path[..i]) {
            break;
        }
        existing = &path[..i];
    }
    before.complete_dirs.contains(existing)
}

/// Files created or modified between two snapshots, shallowest first, at most
/// [`MAX_CHANGED_FILES`]. A file `before` lacks counts as new only when the `before` scan was
/// complete or listed the deepest folder of it that existed to its end (see
/// [`provably_new`]), so a truncated scan never reports a file that was there all along. A
/// truncated `after` scan only reports fewer files.
pub fn changed_files(before: &WorkspaceSnapshot, after: &WorkspaceSnapshot) -> Vec<String> {
    let mut changed: Vec<String> = after
        .files
        .iter()
        .filter_map(|(path, sig)| match before.files.get(path) {
            // Same size and times: changed only if a content hash says so.
            Some(prev) if prev == sig => match (before.hashes.get(path), after.hashes.get(path)) {
                (Some(a), Some(b)) if a != b => Some(path.clone()),
                _ => None,
            },
            Some(_) => Some(path.clone()),
            None if !before.truncated || provably_new(before, path) => Some(path.clone()),
            None => None,
        })
        .collect();
    changed.sort_by(|a, b| {
        a.matches('/')
            .count()
            .cmp(&b.matches('/').count())
            .then_with(|| a.cmp(b))
    });
    changed.truncate(MAX_CHANGED_FILES);
    changed
}

/// Whether a workspace path is an HTML page (gets a preview card).
pub fn is_html(rel: &str) -> bool {
    matches!(
        rel.rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref(),
        Some("html" | "htm")
    )
}

/// FNV-1a hash of the plain file `rel` under `root`, for `file.change`; very large files hash
/// their size and modification time instead. The file is opened one folder at a time without
/// following any link (`crate::preview::open`), so a file or folder swapped for a symlink
/// after the scan never leads outside the workspace: `None`.
pub fn file_hash(root: &Path, rel: &str) -> Option<String> {
    use std::io::Read;
    let parts = crate::preview::split(rel).ok()?;
    let opened = crate::preview::open(root, &parts).ok()?;
    // A folder opens its index.html; only the file itself counts.
    if opened.rel != rel {
        return None;
    }
    let mut file = opened.file;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 * 1024 {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return Some(crate::util::fnv_hex(
            format!("{}:{mtime}", meta.len()).as_bytes(),
        ));
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    Some(format!("{h:016x}"))
}

// ---------- write-permission refusals ----------

/// Phrases that only a refusal uses: the agent saying its writes were not allowed.
const REFUSAL_PHRASES: &[&str] = &[
    "permission hasn't been granted",
    "permission has not been granted",
    "permissions haven't been granted",
    "permissions have not been granted",
    "permission wasn't granted",
    "permission was not granted",
    "write was blocked",
    "writes were blocked",
    "writes are blocked",
    "write was denied",
    "writes were denied",
    "edit was denied",
    "edits were denied",
    "read-only file system",
    "approve the write",
    "grant write permission",
    "grant me write",
    "grant permission to write",
    "grant permission to create",
    "need write permission",
    "needs write permission",
    "need permission to write",
    "need permission to create",
    "need write access",
    "needs write access",
];

/// The agent saying it could not do something ("I can't", "I'm unable", "I don't have").
const INABILITY: &[&str] = &[
    "i can't",
    "i cannot",
    "i can not",
    "i couldn't",
    "i could not",
    "i'm unable",
    "i am unable",
    "i was unable",
    "i wasn't able",
    "i was not able",
    "i'm not able",
    "i am not able",
    "i don't have",
    "i do not have",
    "i didn't have",
    "i did not have",
    "i lack",
    "i'm not allowed",
    "i am not allowed",
    "i wasn't allowed",
    "i was not allowed",
    "i'm not permitted",
    "i am not permitted",
    // Without a subject, only when writing follows at once ("unable to write index.html");
    // "Viewers can't edit" in a permissions page is not the agent speaking.
    "unable to",
    "failed to",
];

/// Inabilities that are themselves about permission ("I'm not allowed to", "I'm not
/// permitted to"): any write verb right after them is a refusal.
const PERMISSION_INABILITY: &[&str] = &[
    "i'm not allowed",
    "i am not allowed",
    "i wasn't allowed",
    "i was not allowed",
    "i'm not permitted",
    "i am not permitted",
];

/// Verbs that are a write capability on their own ("I can't write", "unable to save").
const WRITE_VERBS: &[&str] = &["write", "writing", "save", "saving"];

/// Verbs that are a write capability only with a file as their object ("I can't create the
/// file", "I couldn't create index.html"), not "I can't create the page without the totals".
const FILE_VERBS: &[&str] = &[
    "create",
    "creating",
    "edit",
    "editing",
    "modify",
    "modifying",
];

/// Words skipped between an inability and its verb ("I can't seem to write", "I was unable
/// to actually save").
const INABILITY_FILLERS: &[&str] = &[
    "to",
    "be",
    "seem",
    "actually",
    "currently",
    "really",
    "directly",
    "even",
    "just",
    "any",
];

/// Objects that make a [`FILE_VERBS`] verb a file write.
const FILE_OBJECTS: &[&str] = &[
    "file",
    "files",
    "folder",
    "folders",
    "directory",
    "directories",
];

/// What, elsewhere in the sentence, makes "I can't … create" or "I don't have … access" about
/// write permission rather than about missing information.
const WRITE_CONTEXT: &[&str] = &[
    "read-only",
    "readonly",
    "workspace",
    "file access",
    "file system",
    "filesystem",
    "sandbox",
    "blocked",
    "denied",
    "policy",
];

/// A word of a clause, with surrounding punctuation trimmed but a filename's dots kept
/// (`index.html`).
fn clause_words(clause: &str) -> Vec<&str> {
    clause
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_')))
        .filter(|w| !w.is_empty())
        .collect()
}

/// A filename like `index.html` or `page.svg` (a dot between word characters).
fn is_filename(word: &str) -> bool {
    word.rsplit_once('.').is_some_and(|(stem, ext)| {
        stem.chars().any(|c| c.is_alphabetic())
            && !ext.is_empty()
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// File formats that, before a [`FILE_NOUNS`] noun, make it a file ("an HTML page").
const FILE_FORMATS: &[&str] = &[
    "html", "htm", "svg", "css", "js", "json", "csv", "markdown", "md", "xml", "pdf",
];

/// Nouns that are a file when a [`FILE_FORMATS`] word comes before them.
const FILE_NOUNS: &[&str] = &["page", "pages", "document", "documents", "image", "images"];

/// Words that end a create/edit verb's object ("create the page *for* the split").
const OBJECT_ENDS: &[&str] = &[
    "because", "since", "as", "for", "from", "with", "in", "into", "on", "at", "to", "here",
    "there", "and", "or", "but", "so", "that", "which", "without", "until", "unless", "before",
    "till", "if", "when",
];

/// Words that open a condition or reason on an inability ("I can't create the HTML page
/// without the totals", "Because I can't read the photo, I can't …"): the reason decides.
const REASONS: &[&str] = &[
    "without", "until", "till", "unless", "before", "because", "since",
];

/// What an "I don't have" names when it lacks a write capability: "the ability to write",
/// "a way to save", "access to create files".
const CAPABILITY_NOUNS: &[&str] = &[
    "ability",
    "capability",
    "means",
    "way",
    "right",
    "rights",
    "access",
    "tool",
    "tools",
];

/// Words skipped before a [`CAPABILITY_NOUNS`] noun ("the", "any").
const DETERMINERS: &[&str] = &[
    "the",
    "a",
    "an",
    "any",
    "enough",
    "sufficient",
    "necessary",
    "required",
    "proper",
];

/// Whether `words` (right after a create/edit verb) start with a file as the object: a file
/// noun or filename within a few words ("the requested HTML file", "index.html"), or a format
/// before a page noun ("an interactive HTML page"). A condition or reason after it ("without
/// the totals") is judged by [`write_refusal`].
fn file_object(words: &[&str]) -> bool {
    let object: Vec<&str> = words
        .iter()
        .copied()
        .take_while(|w| !OBJECT_ENDS.contains(w))
        .take(6)
        .collect();
    let is_file = object
        .iter()
        .any(|w| FILE_OBJECTS.contains(w) || is_filename(w))
        || object
            .windows(2)
            .any(|p| FILE_FORMATS.contains(&p[0]) && FILE_NOUNS.contains(&p[1]));
    is_file
}

/// Whether the words right after an inability name a write capability directly: a write verb
/// ("write", "save"), or a create/edit verb whose object is a file ("create the file", "create
/// index.html"). `skip` lets fillers come first ("I can't seem to write").
fn names_write_capability(words: &[&str], skip: bool) -> bool {
    let mut at = 0;
    if skip {
        while words.get(at).is_some_and(|w| INABILITY_FILLERS.contains(w)) {
            at += 1;
        }
    }
    let Some(verb) = words.get(at) else {
        return false;
    };
    // "write down the totals" is noting something, not writing a file.
    (WRITE_VERBS.contains(verb) && words.get(at + 1) != Some(&"down"))
        || (FILE_VERBS.contains(verb) && file_object(&words[at + 1..]))
}

/// Whether what follows "I don't have" / "I lack" is a write capability: write or file access
/// or permission ("write access", "file write access", "permission to …"), or a capability to
/// write ("the ability to write files"). "To" is not skipped: "I don't have to write" is no need.
fn lacks_write_capability(words: &[&str]) -> bool {
    let near = &words[..words.len().min(5)];
    if names_write_permission(words, 5)
        || near.windows(2).any(|p| {
            matches!(p[0], "write" | "writing" | "file" | "files")
                && matches!(p[1], "access" | "rights")
        })
    {
        return true;
    }
    let mut at = 0;
    while words.get(at).is_some_and(|w| DETERMINERS.contains(w)) {
        at += 1;
    }
    words.get(at).is_some_and(|w| CAPABILITY_NOUNS.contains(w))
        && words.get(at + 1) == Some(&"to")
        && names_write_capability(&words[at + 2..], true)
}

/// Verbs that make "permission to …" about reading an input, not writing ("I don't have
/// permission to view the photo").
const READ_VERBS: &[&str] = &[
    "view", "read", "see", "open", "access", "look", "download", "fetch", "load", "display",
    "inspect", "process", "analyze", "analyse", "get", "retrieve", "use",
];

/// Places whose access is the workspace itself ("permission to access the folder"), not an
/// input.
const WORKSPACE_PLACES: &[&str] = &[
    "workspace",
    "folder",
    "folders",
    "directory",
    "directories",
    "filesystem",
];

/// Objects that make a read permission one over the workspace ("permission to access the
/// files", "permission to use the tools"), besides [`WORKSPACE_PLACES`].
const WRITE_TARGETS: &[&str] = &["file", "files", "tool", "tools", "disk"];

/// Writes that, in a read permission's object, make it a write one ("permission to read or
/// write files", "permission to use the write tool").
const WRITE_WORDS: &[&str] = &[
    "write",
    "writes",
    "writing",
    "edit",
    "edits",
    "editing",
    "create",
    "creating",
    "save",
    "saving",
    "modify",
    "modifying",
];

/// Words that make a read permission's object an input ("the photo", "the attached files").
const INPUT_WORDS: &[&str] = &[
    "photo",
    "photos",
    "image",
    "images",
    "picture",
    "pictures",
    "receipt",
    "receipts",
    "attachment",
    "attachments",
    "attached",
    "upload",
    "uploads",
    "uploaded",
    "screenshot",
    "screenshots",
    "scan",
    "scans",
    "scanned",
];

/// Whether "permission to <verb> <object>" (`object` right after a [`READ_VERBS`] verb) is
/// about reading an input: the object, up to where it ends ([`OBJECT_ENDS`], but "or" and
/// "and" go on: "read or write files"), names no write and either no file, tool or workspace
/// ("the photo") or an input ("the attached files").
fn reads_input(object: &[&str]) -> bool {
    let object: Vec<&str> = object
        .iter()
        .copied()
        .take_while(|w| matches!(*w, "or" | "and") || !OBJECT_ENDS.contains(w))
        .take(6)
        .collect();
    let writes = object.iter().any(|w| WRITE_WORDS.contains(w));
    let target = object
        .iter()
        .any(|w| WRITE_TARGETS.contains(w) || WORKSPACE_PLACES.contains(w));
    let input = object.iter().any(|w| INPUT_WORDS.contains(w));
    !writes && (!target || input)
}

/// Whether `words` name a permission within their first `within` words, other than one to
/// read an input: "permission", "permission to write", "permission to access the files", but
/// not "permission to view the photo" or "permission to access the receipt".
fn names_write_permission(words: &[&str], within: usize) -> bool {
    words
        .iter()
        .take(within)
        .enumerate()
        .filter(|(_, w)| matches!(**w, "permission" | "permissions"))
        .any(|(i, _)| {
            let reading = words.get(i + 1) == Some(&"to")
                && words.get(i + 2).is_some_and(|v| READ_VERBS.contains(v))
                && reads_input(&words[(i + 3).min(words.len())..]);
            !reading
        })
}

/// Words that, in a condition or reason, name a write restriction rather than missing
/// information ("until you approve it", "since my tools are restricted").
const POLICY_WORDS: &[&str] = &[
    "approval",
    "approve",
    "approves",
    "approved",
    "grant",
    "grants",
    "granted",
    "enable",
    "enables",
    "enabled",
    "sandbox",
    "sandboxed",
    "read-only",
    "readonly",
    "write-protected",
    "restricted",
    "restriction",
    "restrictions",
    "denied",
    "blocked",
    "policy",
    "allow",
    "allows",
    "allowed",
    "permitted",
    "permit",
    "permits",
];

/// Whether a condition, reason, or inability (`words`) names a write restriction: a
/// [`POLICY_WORDS`] word, "read only", a write permission ([`names_write_permission`]), or
/// write/file access, rights or tools ("without write access", "since I have no file tools").
/// Missing information ("without the totals", "because I can't read the photo") does not.
fn names_policy(words: &[&str]) -> bool {
    words.iter().any(|w| POLICY_WORDS.contains(w))
        || words.windows(2).any(|p| {
            (p[0] == "read" && p[1] == "only")
                || (matches!(
                    p[0],
                    "write" | "writing" | "file" | "files" | "filesystem" | "edit" | "editing"
                ) && matches!(
                    p[1],
                    "access" | "permission" | "permissions" | "rights" | "tool" | "tools"
                ))
        })
        || names_write_permission(words, words.len())
        // "without the ability to write", "since I don't have a way to save files".
        || words.iter().enumerate().any(|(i, w)| {
            matches!(*w, "without" | "no" | "lack" | "lacking" | "have")
                && lacks_write_capability(&words[i + 1..])
        })
        // "without access to this folder", not "without access to the photo".
        || words.iter().enumerate().any(|(i, w)| {
            *w == "access"
                && words
                    .iter()
                    .skip(i + 1)
                    .take(4)
                    .any(|p| WORKSPACE_PLACES.contains(p))
        })
}

/// Separators between the clauses of a sentence.
const CLAUSE_SEPARATORS: &[char] = &[',', ';', ':', '(', ')', '—', '–'];

/// Words skipped before a leading condition ("Sorry, but without the totals, …").
const LEADING_FILLERS: &[&str] = &[
    "but",
    "and",
    "sorry",
    "unfortunately",
    "however",
    "also",
    "still",
    "just",
    "then",
    "yet",
];

/// Words that open a condition or reason only when it is missing something ("if I don't have
/// the totals", "as I don't know the tip"), not "as requested" or "when you're ready".
const NEGATED_REASONS: &[&str] = &["if", "as", "when"];

/// Words that make a [`NEGATED_REASONS`] condition one of something missing.
const NEGATIONS: &[&str] = &[
    "not", "no", "don't", "dont", "doesn't", "didn't", "haven't", "hasn't", "can't", "cannot",
    "couldn't", "isn't", "aren't", "without", "missing", "lack", "unknown", "unclear",
];

/// Whether `words[at]` opens a condition or reason: a [`REASONS`] word, "due to", or a
/// [`NEGATED_REASONS`] word with a negation in the few words after it.
fn reason_at(words: &[&str], at: usize) -> bool {
    let Some(w) = words.get(at) else {
        return false;
    };
    REASONS.contains(w)
        || (*w == "due" && words.get(at + 1) == Some(&"to"))
        || (NEGATED_REASONS.contains(w)
            && words
                .iter()
                .skip(at + 1)
                .take(4)
                .any(|n| NEGATIONS.contains(n)))
}

/// Whether `words` open with a condition or reason ([`reason_at`]), after `skip`-able fillers.
fn opens_with_reason(words: &[&str], skip: &[&str]) -> bool {
    let mut at = 0;
    while words.get(at).is_some_and(|w| skip.contains(w)) {
        at += 1;
    }
    reason_at(words, at)
}

/// Whether `sentence` opens, after fillers, with "without" and a write capability ("Without
/// the ability to write files, I pasted the HTML below", "Sorry, without write access, …"):
/// a write restriction whatever follows. "Without permission to view the photo" is not one.
fn leads_without_write_capability(sentence: &str) -> bool {
    let words: Vec<&str> = sentence
        .split(CLAUSE_SEPARATORS)
        .map(clause_words)
        .find(|c| !c.iter().all(|w| LEADING_FILLERS.contains(w)))
        .unwrap_or_default();
    let at = words
        .iter()
        .position(|w| !LEADING_FILLERS.contains(w))
        .unwrap_or(words.len());
    words.get(at) == Some(&"without") && lacks_write_capability(&words[at + 1..])
}

/// The conditions and reasons attached to an inability that starts at `start` and whose
/// marker ends at `end` in `sentence`: a leading one ("Without the totals, I can't …", "Since
/// I don't have the receipt, I can't …") and a trailing one ("… without the totals", "…, since
/// I don't have the receipt"). Returns the inability's own words (before any trailing reason)
/// and the reasons' words.
fn inability_reasons(sentence: &str, start: usize, end: usize) -> (Vec<&str>, Vec<Vec<&str>>) {
    let mut reasons = Vec::new();
    // Leading: the clause the marker opens, or the one just before it.
    let segments: Vec<&str> = sentence[..start].split(CLAUSE_SEPARATORS).collect();
    let mut leading = segments.iter().rev().map(|s| clause_words(s));
    if let Some(own) = leading.next() {
        let lead = if own.is_empty() || own.iter().all(|w| LEADING_FILLERS.contains(w)) {
            leading.next()
        } else if own
            .iter()
            .all(|w| LEADING_FILLERS.contains(w) || REASONS.contains(w))
        {
            // "Because I can't write files, …": the inability is the reason, not under one.
            None
        } else {
            Some(own)
        };
        if let Some(lead) = lead.filter(|l| opens_with_reason(l, LEADING_FILLERS)) {
            reasons.push(lead);
        }
    }
    // Trailing: a reason word in the inability's own clause, or a next clause that opens with
    // one; the reason runs to the end of the sentence.
    let rest = &sentence[end..];
    let own_end = rest.find(CLAUSE_SEPARATORS).unwrap_or(rest.len());
    let own = clause_words(&rest[..own_end]);
    let reason_start = (0..own.len()).find(|&i| reason_at(&own, i));
    let head = own[..reason_start.unwrap_or(own.len())].to_vec();
    if let Some(at) = reason_start {
        let mut reason = own[at..].to_vec();
        reason.extend(clause_words(&rest[own_end..]));
        reasons.push(reason);
    } else if own_end < rest.len() {
        let after = clause_words(&rest[own_end..]);
        if opens_with_reason(&after, LEADING_FILLERS) {
            reasons.push(after);
        }
    }
    (head, reasons)
}

/// Whether an inability (`marker`, followed by `clause` in a `sentence`) is about writing.
/// Subjectless markers ("unable to", "failed to") must be followed at once by a write; "I don't
/// have" markers must name a write capability ([`lacks_write_capability`]); other "I …" markers
/// count when the inability is directly a write capability ("I can't write", "I'm not able to
/// create index.html"), names permission, or is a create/edit in a sentence about permission
/// ("I can't create the page because the workspace is read-only"). Missing information ("I
/// don't have the totals to create the page", "I can't tell what to write") is not a refusal.
/// A `consequence` ("…, so I can't create the file") is a refusal only through its sentence's
/// reason.
fn inability_is_about_writing(
    marker: &str,
    clause: &str,
    sentence: &str,
    consequence: bool,
) -> bool {
    let words = clause_words(clause);
    let subject =
        marker.starts_with("i ") || marker.starts_with("i'm ") || marker.starts_with("i am ");
    if !subject {
        return names_write_capability(&words, false);
    }
    if marker.ends_with(" have") || marker == "i lack" {
        return lacks_write_capability(&words);
    }
    if !consequence && names_write_capability(&words, true) {
        return true;
    }
    if names_write_permission(&words, 5) {
        return true;
    }
    // The inability's own verb, not one further on ("I can't tell what to write").
    let verb = words.iter().find(|w| !INABILITY_FILLERS.contains(w));
    verb.is_some_and(|v| FILE_VERBS.contains(v) || WRITE_VERBS.contains(v))
        && (PERMISSION_INABILITY.contains(&marker)
            || WRITE_CONTEXT.iter().any(|c| sentence.contains(c)))
}

/// A reply that says the agent could not write (missing permission, blocked writes), when it
/// changed no file. Returns the sentence that says so.
///
/// Real refusal phrasing only, never bare keywords: a reply about permissions ("here is your
/// permissions matrix: Editors have write access, Viewers get Permission denied") is not a
/// refusal. Fenced code blocks (an inline page or table) are ignored.
pub fn write_refusal(reply: &str) -> Option<String> {
    let lower = fold_apostrophes_lower(reply);
    // Drop fenced code: what the agent quotes is not what it says.
    let mut prose = String::new();
    for (k, part) in lower.split("```").enumerate() {
        if k % 2 == 0 {
            prose.push_str(part);
            prose.push('\n');
        }
    }
    let quote = |s: &str| crate::util::one_line(s, 160);
    // Sentences end at `.!?` and line breaks, not at the dot in `index.html`.
    let mut sentences: Vec<&str> = Vec::new();
    let mut begin = 0;
    for (i, c) in prose.char_indices() {
        let next = prose[i + c.len_utf8()..].chars().next();
        if matches!(c, '!' | '?' | '\n') || (c == '.' && next.is_none_or(char::is_whitespace)) {
            sentences.push(&prose[begin..i]);
            begin = i + c.len_utf8();
        }
    }
    sentences.push(&prose[begin..]);
    for sentence in sentences {
        let sentence = sentence.trim();
        if REFUSAL_PHRASES.iter().any(|p| sentence.contains(p)) {
            return Some(quote(sentence));
        }
        // "I got a permission denied error", "the write failed: EACCES (permission denied)".
        if sentence.contains("permission denied")
            && [
                "error", "failed", "eacces", "i got", "i hit", "returned", "refused",
            ]
            .iter()
            .any(|w| sentence.contains(w))
        {
            return Some(quote(sentence));
        }
        if leads_without_write_capability(sentence) {
            return Some(quote(sentence));
        }
        // "I can't create the file", "I don't have permission to write", "I was unable to
        // save": an inability followed, in the same clause and within a few words, by writing.
        for marker in INABILITY {
            let mut from = 0;
            while let Some(at) = sentence[from..].find(marker) {
                let start = from + at;
                let end = start + marker.len();
                from = end;
                // Whole words only ("scan't" is not "can't").
                let before_ok = sentence[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric());
                if !before_ok {
                    continue;
                }
                let clause = sentence[end..]
                    .split([',', ';', ':', '(', ')'])
                    .next()
                    .unwrap_or("");
                // "…, so I can't …": the reason before it decides.
                let consequence = sentence[..start]
                    .split_whitespace()
                    .next_back()
                    .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
                    .is_some_and(|w| matches!(w, "so" | "therefore" | "thus" | "hence"));
                if !inability_is_about_writing(marker, clause, sentence, consequence) {
                    continue;
                }
                // "Without the totals, I can't create the file", "I can't save the page until
                // you tell me the tip": a condition or reason that is missing information makes
                // it a clarification, unless the inability itself or a reason names a write
                // restriction ("without write access", "since my tools are restricted").
                let (head, reasons) = inability_reasons(sentence, start, end);
                let restricted = PERMISSION_INABILITY.contains(marker)
                    || names_policy(&head)
                    || reasons.iter().any(|r| names_policy(r));
                if reasons.is_empty() || restricted {
                    return Some(quote(sentence));
                }
            }
        }
    }
    None
}

/// The error a single-artifact turn ends with when a subscription agent could not write. The
/// turn never switches to another (paid) model on its own.
pub fn refusal_error(agent: &str, said: &str) -> String {
    format!(
        "agent/{agent} did not create the file: it reported missing write permission (\"{said}\"). \
Nothing was written, and planloop did not switch to another model. \
Check that exeat lets {agent} write in this conversation's folder (its policy should allow edits, for example `--permission-mode acceptEdits` for claude), then send the request again."
    )
}

// ---------- the turn's file events ----------

/// The HTML pages to preview: changed files whose content hash was read as a regular file
/// (`file_hash` refuses a symlink swapped in after the scan), never the raw changed list.
fn preview_pages(hashes: &[(String, Option<String>)]) -> Vec<String> {
    hashes
        .iter()
        .filter(|(rel, hash)| hash.is_some() && is_html(rel))
        .map(|(rel, _)| rel.clone())
        .collect()
}

impl Engine {
    /// After a single-artifact turn: every file the turn created or modified in the workspace
    /// gets a `file.change` (`root: "project"`, traced once per run and sent to clients), and
    /// HTML pages get the same automatic `preview` cards a coding run shows. A subscription
    /// agent that changed nothing and said it could not write fails the turn with a clear
    /// error instead of reporting success (and nothing falls back to another model).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finish_artifact_turn(
        &self,
        conv: &str,
        run: &str,
        root: &Path,
        before: &WorkspaceSnapshot,
        outcome: Result<(String, String), ModelError>,
        subscription_agent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(String, String), ModelError> {
        let (reply, alias) = outcome?;
        if cancel.is_cancelled() {
            return Ok((reply, alias));
        }
        let after = snapshot_after_async(root.to_path_buf(), before.clone()).await;
        let changed = changed_files(before, &after);
        if changed.is_empty() {
            if let Some(agent) = subscription_agent {
                if let Some(said) = write_refusal(&reply) {
                    return Err(ModelError::Stream(refusal_error(agent, &said)));
                }
            }
            return Ok((reply, alias));
        }

        // A write tool of this run may already have traced the same file and content.
        let traced: HashSet<(String, String)> = crate::engine::read_trace(&self.paths, conv)
            .iter()
            .filter(|e| e["run"] == run && e["type"] == "file.change" && e["root"] == "project")
            .filter_map(|e| Some((e["path"].as_str()?.into(), e["hash"].as_str()?.into())))
            .collect();
        let root_c = root.to_path_buf();
        let hashes: Vec<(String, Option<String>)> = tokio::task::spawn_blocking(move || {
            changed
                .into_iter()
                .map(|rel| {
                    let h = file_hash(&root_c, &rel);
                    (rel, h)
                })
                .collect()
        })
        .await
        .unwrap_or_default();
        let pages = preview_pages(&hashes);
        for (rel, hash) in hashes {
            let Some(hash) = hash else { continue };
            if !traced.contains(&(rel.clone(), hash.clone())) {
                let _ = self.append(
                    conv,
                    run,
                    "file.change",
                    json!({"path": rel, "hash": hash, "root": "project"}),
                );
            }
            self.emit(
                conv,
                run,
                json!({
                    "type": "file.change",
                    "conv": conv,
                    "run": run,
                    "path": rel,
                    "hash": hash,
                    "root": "project",
                }),
            );
        }
        if !pages.is_empty() {
            self.emit_auto_html_previews(conv, run, root, &pages, cancel)
                .await;
        }
        Ok((reply, alias))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yes(s: &str) {
        assert!(
            looks_like_single_turn_artifact(s),
            "should be an artifact: {s:?}"
        );
    }

    fn no(s: &str) {
        assert!(
            !looks_like_single_turn_artifact(s),
            "should NOT be an artifact: {s:?}"
        );
    }

    #[test]
    fn standalone_single_file_requests_are_artifacts() {
        yes("Make me a quick html file to split this check between the 3 of us, 20% tip");
        yes("make me a quick html file to split this check...");
        yes("Build a single-page HTML calculator");
        yes("Write a standalone SVG diagram of the water cycle");
        yes("Create a standalone HTML/CSS/Markdown file for my reading list");
        yes("Create a standalone Markdown file for the trip packing checklist");
        yes("Make a quick interactive HTML bill splitter");
        yes("Can you make me a single-file HTML page that converts Celsius to Fahrenheit?");
        yes("Please build an interactive single-file html stopwatch");
        yes("Hey, could you build a simple HTML tip calculator for this receipt?");
        yes("I need a quick html page to track my water intake");
        yes("I'd like you to create a one-page HTML invitation for Saturday's party");
        yes("Generate an SVG logo for a coffee shop called Bean There");
        yes("Write a markdown cheatsheet file for vim shortcuts");
        yes("Make a self-contained web page that shows a countdown to New Year");
        yes("Create index.html with a pomodoro timer");
        yes("Build a standalone calculator page");
        yes("Whip up a quick html quiz about the solar system");
    }

    #[test]
    fn artifacts_with_trailing_constraints_stay_artifacts() {
        yes("Make an html bill splitter, no frameworks or build step");
        yes("Build a single-page HTML calculator with no external dependencies");
        yes("Make a standalone html page without any javascript libraries");
        yes("Make me a quick HTML file to split this check, no package.json or test harness");
        yes("Make me an html page, no tip included in the split");
    }

    #[test]
    fn negated_requests_are_not_artifacts() {
        no("Don't make an html file, just tell me the total");
        no("don't make an html file");
        no("Please summarize the receipt, no html or css");
        no("Write a summary without writing code");
        no("Write a short note and avoid creating a web page");
        no("Do not create a standalone html page for this");
        no("Never build an html page for me");
        no("Give me the totals, I don't want an html file");
    }

    #[test]
    fn questions_are_not_artifacts() {
        no("how do I write an html file?");
        no("What is an SVG?");
        no("Explain how to make a single-page html calculator");
        no("why does my html file not load?");
        no("Should I make an html page for this?");
    }

    #[test]
    fn engineering_work_on_a_codebase_is_not_an_artifact() {
        no("Fix the bug in src/app.rs");
        no("Build a page that fixes the bug in src/app.rs");
        no("Create an html report from crates/planloopd/src/engine.rs");
        no("Make an html page and add it to package.json");
        no("Write an html page that reads ./data/config.yaml");
        no("Add unit tests for the html calculator");
        no("Build an html calculator with unit tests");
        no("Make an html calculator and run cargo test");
        no("Create an html page and then run npm test");
        no("Write an html dashboard and add pytest coverage");
        no("Refactor the repo into a single-page html app");
        no("Create a Next.js app with an html landing page");
        no("Build a React single-page calculator");
        no("Make a multi-file html app with separate css and js files");
        no("Create a full-stack todo app with an html frontend and a REST API");
        no("Build an html page backed by a sqlite database");
        no("Create an html page and open a pull request");
        no("Make an html page and commit it to a new branch");
        no("Build an html page for the existing project");
        no("Make a Tailwind html landing page");
        no("Build a standalone python script that writes an html file");
        no("Create a new project with an html page");
        no("Debug the html page");
        no("Optimize our app's html page");
        no("Build an html page with a Django backend");
        no("Create an html page that calls our Express server");
        no("Make an html page in the existing codebase");
        no("Write a standalone CLI calculator in Rust");
    }

    #[test]
    fn edits_and_chat_are_not_artifacts() {
        no("Make the button in index.html blue");
        no("Make it an html page");
        no("Update index.html to show the tip");
        no("Change the page title");
        no("Thanks, that looks great");
        no("Make me a sandwich");
        no("Write me a poem about the sea");
        no("Build a birdhouse");
        // Markdown is how chat replies are written: no file unless one is asked for.
        no("Write me a summary in markdown");
        no("Write me a one page summary of this article");
        no("Write an html email to my team about Friday");
        no("");
        no("   ");
    }

    #[test]
    fn long_specifications_are_not_quick_artifacts() {
        let long = format!("Make an html page that {}", "does a thing and ".repeat(200));
        no(&long);
    }

    #[test]
    fn code_paths_are_detected() {
        for t in [
            "src/app.rs",
            "crates/planloopd/src/lib.rs",
            "./build.sh",
            "../x",
            "package.json",
            "Cargo.toml",
            "main.py",
            "`src/main.rs`",
            ".github",
            "Makefile",
        ] {
            assert!(names_code_path(&t.to_lowercase()), "{t}");
        }
        for t in [
            "html/css/markdown",
            "index.html",
            "notes.md",
            "1/3",
            "$45.20",
            "https://example.com/app.js",
            ".html",
            "photo.jpeg",
            "e.g.",
        ] {
            assert!(!names_code_path(t), "{t}");
        }
    }

    #[test]
    fn instruction_is_appended_to_the_latest_user_message() {
        let mut h = vec![
            json!({"role": "user", "content": "earlier"}),
            json!({"role": "assistant", "content": "ok"}),
            json!({"role": "user", "content": "Make me a quick html file"}),
        ];
        add_instruction(&mut h);
        let last = h[2]["content"].as_str().unwrap();
        assert!(last.starts_with("Make me a quick html file\n\n[Single-file request]"));
        assert!(last.contains(SINGLE_ARTIFACT_INSTRUCTION));
        assert_eq!(h[0]["content"], "earlier");

        // Image attachments keep their parts; the instruction is one more text part.
        let mut h = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "Split this check"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
        ]})];
        add_instruction(&mut h);
        let parts = h[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1]["type"], "image_url");
        assert!(parts[2]["text"]
            .as_str()
            .unwrap()
            .contains(SINGLE_ARTIFACT_INSTRUCTION));
    }

    #[test]
    fn snapshot_diff_reports_new_and_modified_files_only() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("old.html"), "<p>old</p>").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
        let before = snapshot_workspace(root);
        assert!(before.files.contains_key("package.json"));

        std::fs::write(root.join("index.html"), "<title>Split</title>").unwrap();
        std::fs::write(root.join("old.html"), "<p>old, but longer now</p>").unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref").unwrap();
        std::fs::write(root.join("node_modules/x/i.js"), "x").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/notes.md"), "# n").unwrap();
        std::os::unix::fs::symlink(root.join("index.html"), root.join("link.html")).unwrap();
        let after = snapshot_workspace(root);
        let changed = changed_files(&before, &after);
        assert_eq!(changed, vec!["index.html", "old.html", "sub/notes.md"]);
        assert!(is_html("index.html") && is_html("A.HTM") && !is_html("sub/notes.md"));

        // A truncated "before" never reports files that were simply not reached.
        let truncated = WorkspaceSnapshot {
            truncated: true,
            ..Default::default()
        };
        assert!(changed_files(&truncated, &after).is_empty());
    }

    #[test]
    fn a_truncated_scan_still_sees_new_files_in_fully_listed_folders() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(root.join("notes.md"), "# n").unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        for i in 0..MAX_SCAN_ENTRIES + 100 {
            std::fs::write(root.join(format!("data/row{i}.txt")), "").unwrap();
        }
        let before = snapshot_workspace(root);
        assert!(before.truncated);
        assert!(
            before.complete_dirs.contains(""),
            "{:?}",
            before.complete_dirs
        );
        assert!(!before.complete_dirs.contains("data"));

        std::fs::write(root.join("index.html"), "<p>new</p>").unwrap();
        std::fs::write(root.join("data/new.html"), "<p>new</p>").unwrap();
        let mut after = snapshot_workspace(root);
        // Whether or not the capped listing reached it, a file in the truncated folder is
        // never reported as new.
        after
            .files
            .entry("data/new.html".into())
            .or_insert(FileSig {
                len: 10,
                mtime_nanos: 1,
                ctime_nanos: 1,
                ino: 1,
            });
        assert_eq!(changed_files(&before, &after), vec!["index.html"]);
    }

    #[test]
    fn only_fully_listed_folders_are_complete() {
        let before = WorkspaceSnapshot {
            truncated: true,
            complete_dirs: HashSet::from(["".to_string(), "docs".to_string()]),
            dirs: ["docs", "docs/deep", "other"]
                .into_iter()
                .map(String::from)
                .collect(),
            ..Default::default()
        };
        let sig = FileSig {
            len: 1,
            mtime_nanos: 1,
            ctime_nanos: 1,
            ino: 1,
        };
        let after = WorkspaceSnapshot {
            files: [
                "a.html",
                "docs/b.md",
                "docs/deep/c.md",
                "other/d.md",
                "docs/fresh/e.md",
                "other/fresh/f.md",
            ]
            .into_iter()
            .map(|p| (p.to_string(), sig))
            .collect(),
            ..Default::default()
        };
        // A folder new under a fully listed one is new; under a partly listed one, unknown.
        assert_eq!(
            changed_files(&before, &after),
            vec!["a.html", "docs/b.md", "docs/fresh/e.md"]
        );
    }

    #[test]
    fn a_truncated_scan_sees_files_in_new_folders() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(root.join("notes.md"), "# n").unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        for i in 0..MAX_SCAN_ENTRIES + 100 {
            std::fs::write(root.join(format!("data/row{i}.txt")), "").unwrap();
        }
        let before = snapshot_workspace(root);
        assert!(before.truncated);
        assert!(before.complete_dirs.contains("") && before.dirs.contains("data"));

        std::fs::create_dir_all(root.join("report/sub")).unwrap();
        std::fs::write(root.join("report/index.html"), "<p>r</p>").unwrap();
        std::fs::write(root.join("report/sub/page.html"), "<p>p</p>").unwrap();
        std::fs::write(root.join("index.html"), "<p>new</p>").unwrap();
        std::fs::write(root.join("data/new2.html"), "<p>new</p>").unwrap();
        let mut after = snapshot_after(root, &before);
        // `after` is capped too and may not reach every file: add the ones it missed.
        for p in [
            "index.html",
            "report/index.html",
            "report/sub/page.html",
            "data/new2.html",
        ] {
            after.files.entry(p.into()).or_insert(FileSig {
                len: 10,
                mtime_nanos: 1,
                ctime_nanos: 1,
                ino: 1,
            });
        }
        assert_eq!(
            changed_files(&before, &after),
            vec!["index.html", "report/index.html", "report/sub/page.html"]
        );
    }

    #[test]
    fn an_unlistable_folder_is_never_complete() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let locked = d.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = std::fs::read_dir(&locked).is_err();
        let snap = snapshot_workspace(d.path());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(snap.complete_dirs.contains(""));
        // Root ignores mode bits; only check when the folder really could not be listed.
        if unreadable {
            assert!(!snap.complete_dirs.contains("locked"));
        }
    }

    #[test]
    fn preview_pages_skip_files_whose_hash_failed() {
        let hashes = vec![
            ("index.html".to_string(), Some("h1".to_string())),
            ("swapped.html".to_string(), None),
            ("notes.md".to_string(), Some("h2".to_string())),
            ("sub/Page.HTM".to_string(), Some("h3".to_string())),
        ];
        assert_eq!(preview_pages(&hashes), vec!["index.html", "sub/Page.HTM"]);
    }

    #[test]
    fn subject_inabilities_about_writing_are_refusals() {
        for reply in [
            "I'm unable to write index.html.",
            "I'm not able to create index.html.",
            "I'm not allowed to write files.",
            "I'm not permitted to save.",
            "I am unable to save the page here.",
            "I can't write the file.",
            "I couldn't create index.html.",
            "I can't save index.html.",
            "I can't create the file.",
            "I don't have write access to /work.",
            "I can't seem to write anything here.",
            "I can't create the page because the workspace is read-only.",
        ] {
            assert!(write_refusal(reply).is_some(), "{reply}");
        }
    }

    #[test]
    fn clarifying_inabilities_are_not_refusals() {
        for reply in [
            "I don't have the receipt totals to create the page — can you upload a clearer photo?",
            "I can't see the receipt clearly enough to create the page",
            "I can't create the page without the totals. Could you type them in?",
            "I didn't have the tip percentage, so I used 20%. Created split.html.",
            "I cannot tell which items are shared. Can you list them?",
            "I'm unable to read the photo. Could you send it again?",
            "Unable to create the page until I know how many people are splitting it.",
        ] {
            assert!(write_refusal(reply).is_none(), "{reply}");
        }
    }

    #[test]
    fn refusal_edge_cases() {
        for reply in [
            "I can't create a new HTML file.",
            "I can't create the requested HTML file.",
            "I don't have the ability to write files.",
            "I do not have file write access.",
            "I can't create an interactive HTML page.",
            "I couldn't create the new SVG file.",
            "I don't have the permission to create files.",
            "I lack write access to this folder.",
            "I didn't have access to write files.",
            "I wasn't able to edit the existing index.html.",
            "Unable to create the requested HTML file.",
            "I can't create the HTML file without write access.",
            "I can't create index.html because I don't have write access.",
            "I can't create the file because the folder is read-only.",
            "The workspace is read-only, so I can't create the file.",
            "I don't have write access, so I can't create the file.",
        ] {
            assert!(write_refusal(reply).is_some(), "{reply}");
        }
        for reply in [
            "I don't have access to the receipt photo in the workspace — can you re-upload it?",
            "I can't access the file in the workspace.",
            "I can't tell what to write for the tip policy — 15% or 20%?",
            "I don't have to write a new file — your page already handles this.",
            "I don't have the totals for the HTML file in the workspace.",
            "I can't create the HTML page without the totals.",
            "I can't create an HTML page until you tell me the tip.",
            "I don't have access to the photo, could you send it again?",
            "I can't open the file in the sandbox.",
            "I do not have to create a new file.",
            "I can't figure out what to save the tip as in the workspace.",
            "I can't create the file because I don't have the totals.",
            "I don't have the receipt photo, so I can't create the file.",
            "I couldn't read the photo, so I couldn't write the totals.",
            "I don't have access to write down the totals.",
            "I don't have the ability to write down what you said.",
        ] {
            assert!(write_refusal(reply).is_none(), "{reply}");
        }
    }

    #[test]
    fn missing_info_conditions_are_clarifications() {
        for reply in [
            "Without the totals, I can't create the HTML file.",
            "Since I don't have the receipt, I can't create the file.",
            "I can't write the HTML file until you tell me the tip.",
            "I can't save the page without the totals.",
            "I can't save the totals because I can't read the photo.",
            "I can't save the file without the totals.",
            "I don't have permission to view the photo.",
            "I don't have permission to read the receipt.",
            "I don’t have permission to access the photo.",
            "Until you share the receipt, I can't create the file.",
            "Because I can't read the photo, I can't create the file.",
            "Sorry — without the totals I can’t save the file.",
            "I can't create the HTML file unless you provide the numbers.",
            "I can't create the HTML file since I don't have the receipt.",
            "I can't save the file, since I don't have the totals.",
            "I can't create the file before you send the totals.",
            "I can't create files due to missing totals.",
            "Because I don't have permission to view the photo, I can't create the file.",
            "Unable to save the page without the totals.",
            "I can't create the file if I don't have the totals.",
            "I can't create the HTML file as I don't have the totals.",
            "I can't write the file when I don't know the tip.",
            "If I don't have the totals, I can't create the file.",
            "As I don't know the tip, I can't write the file.",
            "I don't have permission to access the attached files.",
            "I don't have permission to view the photo file.",
            "Without the ability to see the photo, I can't create the file.",
            "Without permission to view the photo, I pasted the HTML below.",
            "I don't have the tools to read the photo.",
        ] {
            assert!(write_refusal(reply).is_none(), "{reply}");
        }
    }

    #[test]
    fn bare_and_policy_conditioned_inabilities_are_refusals() {
        for reply in [
            // Bare.
            "I can't create a new HTML file.",
            "I can't create the requested HTML file.",
            "I'm unable to create a new HTML file.",
            "I can't write a new file here.",
            "I couldn't save the new HTML file.",
            "I can't create new files.",
            "I don't have the ability to write files.",
            "I do not have file write access.",
            "I can't create an interactive HTML page.",
            "I don't have write access.",
            "I don't have permission.",
            "I lack permission to write.",
            "I am not allowed to create a new HTML file.",
            "I don't have permission to edit.",
            "I don’t have permission to write to this folder.",
            "I don't have permission to access the workspace.",
            "Because I can't write files, I pasted the HTML below.",
            // Conditioned on a write restriction.
            "Without write permission, I can't save the file.",
            "I can't create the HTML file without write access.",
            "I can't save the file until you grant write permission.",
            "Because I'm in read-only mode, I can't create the HTML file.",
            "Since my tools are restricted, I can't write files.",
            "I can't create files until exeat allows edits.",
            "I can't write files unless you approve the edit.",
            "I can't create files due to the sandbox.",
            "I can't create the HTML file without access to this folder.",
            "Without the totals I can't save the file, and I don't have write access anyway.",
            "I'm not allowed to create the file without the totals.",
            // A permission over files, tools or writing, not an input.
            "I don't have permission to access the files.",
            "I don't have permission to access files here.",
            "I don't have permission to use the write tool.",
            "I don't have permission to read or write files.",
            "Without the ability to write, I can't save the file.",
            "Without access to create files, I can't save the page.",
            // "if", "as", "when" without something missing are no clarification.
            "I can't create the file as requested.",
            "I can't create the file as you asked.",
            "I can't write files when the workspace is read-only.",
            "I can't create the file if the workspace is read-only.",
            "I can't create the HTML file as I don't have write access.",
            "I can't save the file if I don't have permission.",
            "I can't create the file when I'm not allowed to write.",
            "If I can't write files, I'll paste the HTML below.",
            "I can't create the file as I don't have the tools to write files.",
            "I don't have the tools to create the file.",
            "Without the ability to write files, I pasted the HTML below.",
            "Sorry, but without write access, here is the HTML instead.",
        ] {
            assert!(write_refusal(reply).is_some(), "{reply}");
        }
    }

    #[test]
    fn file_hash_matches_fnv_of_contents() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.html");
        std::fs::write(&p, "<p>hi</p>").unwrap();
        assert_eq!(
            file_hash(d.path(), "a.html").unwrap(),
            crate::util::fnv_hex(b"<p>hi</p>")
        );
        assert!(file_hash(d.path(), "missing").is_none());
    }

    #[test]
    fn write_refusals_are_detected() {
        assert!(write_refusal(
            "I can't create the file: write permission hasn't been granted for /work."
        )
        .is_some());
        assert!(write_refusal("I don't have permission to write files here.").is_some());
        assert!(write_refusal("Every write was blocked by the sandbox.").is_some());
        assert!(write_refusal("Created index.html with a tip calculator.").is_none());
        let msg = refusal_error("claude", "write permission hasn't been granted");
        assert!(msg.contains("agent/claude"));
        assert!(msg.contains("did not switch to another model"));
    }

    #[test]
    fn curly_apostrophes_negate_like_straight_ones() {
        no("Don’t make an html file, just tell me the total");
        no("don‘t make an html file");
        no("Please summarize it, I donʼt want an html file");
        no("Give me the totals, I won’t need an html page");
        // A curly negation still only suppresses the words it governs.
        yes("Make me a quick html file, I won’t need a build step");
        yes("I can’t use frameworks. Make a quick html file");
        yes("Make an html bill splitter, don’t use frameworks");
    }

    #[test]
    fn attachment_filenames_are_not_project_paths() {
        yes("Here's Photo.jpeg — make me a quick html file to split this check");
        yes("Make me a quick html file from IMG_1234.HEIC to split this check");
        yes("Make me a quick html file to split receipt.png");
        yes("Make me a quick html file to split /Users/me/Desktop/receipt.png");
        yes("Make me a quick html file to split ~/Downloads/receipt.jpg");
        yes("Make me a quick html page from the .HEIC I attached");
        yes("Make a quick html file to split the check in scan.pdf");
        for t in [
            "photo.jpeg",
            "img_1234.heic",
            "receipt.png",
            "/users/me/desktop/receipt.png",
            "~/downloads/receipt.jpg",
            "./receipt.png",
            ".heic",
            "(receipt.png)",
        ] {
            assert!(!names_code_path(t), "{t}");
        }
        // A project folder stays a project path whatever the file is.
        assert!(names_code_path("src/assets/logo.png"));
        // Project files, leaving the workspace, hidden folders, subfolders of `.` and
        // system paths win over the attachment exemption.
        for t in [
            "requirements.txt",
            "CMakeLists.txt",
            "cmakelists.txt",
            "./requirements.txt",
            "../secrets.txt",
            "docs/../../notes.txt",
            "/etc/notes.txt",
            "./data/users.csv",
            "~/.ssh/notes.txt",
            "./.env",
            "~/projects/app/data.csv",
        ] {
            assert!(names_code_path(t), "{t}");
        }
        for t in [
            "~/receipt.png",
            "~/Downloads/Receipt.JPG",
            "IMG_1234.HEIC",
            ".txt",
        ] {
            assert!(!names_code_path(t), "{t}");
        }
        no("Make me a quick html file to split ./data/users.csv");
        no("Make me a quick html page from ../secrets.txt");
        no("Make an html page listing ~/.ssh/notes.txt");
        assert!(names_code_path("src/"));
        no("Make an html page in src/");
        no("Make an html gallery of src/assets/logo.png");
    }

    #[test]
    fn edits_of_existing_files_are_not_artifacts() {
        no("update index.html");
        no("Update index.html to show the tip");
        no("fix split.html");
        no("edit my html file");
        no("Edit the html file so the tip is 18%");
        no("Make index.html responsive");
        no("Make split.html work on mobile");
        no("make me split.html with a darker theme");
        no("Write to index.html a tip calculator");
        no("Create an html page and update index.html");
        no("Build an html calculator, then change the existing html file");
        no("Rewrite my html file as a standalone page");
        // Naming the new file, or describing what the new page does, is fine.
        yes("Create index.html with a pomodoro timer");
        yes("Write split.html: a quick bill splitter");
        yes("Make a quick html file to split the check and update the total when I change the tip");
        yes("Make an html calculator that lets me change the page color");
    }

    #[test]
    fn engineering_signals_reject_even_with_html() {
        no("Make an html page and add a script to package.json");
        no("Make an html page listing Cargo.toml deps");
        no("Build an html page under src/pages");
        no("Make an html page and open a PR");
        no("Make an html page and add tests");
        no("Make a Vue html page");
        no("Make a quick html file and push it to git");
    }

    #[test]
    fn a_request_after_a_question_is_still_a_request() {
        yes("Can you read this receipt? Make me a quick html file to split this check");
        yes("Can you read this receipt?? Then make me a quick html file to split this check.");
        yes("What's the total? Make me a quick html file to split it");
        yes("Thanks! Now build a single-page HTML calculator");
        // The question is the request, or the request is itself a question.
        no("What's the total? How do I make an html file to split it?");
        no("How do I write an html file? Explain it.");
        // A format in an earlier question does not make a later request a file.
        no("Should I make an html page for this? Write me a summary.");
        // Negations still win across sentences.
        no("Don't make an html file. Just tell me the total");
        no("Don’t make an html file — make a markdown note instead");
    }

    #[test]
    fn racy_same_size_rewrites_are_seen() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let p = root.join("index.html");
        std::fs::write(&p, "<p>aaaa</p>").unwrap();
        let before = snapshot_workspace(root);
        let sig = before.files["index.html"];
        // Freshly written, so its content is hashed.
        assert!(before.hashes.contains_key("index.html"), "{before:?}");

        // Same length, same mtime (a coarse filesystem's single tick), same inode.
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::fs::write(&p, "<p>bbbb</p>").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let after = snapshot_after(root, &before);
        assert_eq!(after.files["index.html"].len, sig.len);
        assert_eq!(after.files["index.html"].mtime_nanos, sig.mtime_nanos);
        assert_eq!(changed_files(&before, &after), vec!["index.html"]);

        // Even if size and every time matched, differing content hashes report the file.
        let mut fake_after = before.clone();
        fake_after
            .hashes
            .insert("index.html".into(), "different".into());
        assert_eq!(changed_files(&before, &fake_after), vec!["index.html"]);
        // And identical content is not a change.
        let same = snapshot_after(root, &after);
        assert!(changed_files(&after, &same).is_empty());
    }

    #[test]
    fn snapshot_never_follows_symlinks_out_of_the_workspace() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.html"), "<p>secret</p>").unwrap();
        std::fs::create_dir_all(outside.path().join("deep")).unwrap();
        std::fs::write(outside.path().join("deep/x.html"), "<p>x</p>").unwrap();
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let before = snapshot_workspace(root);
        std::os::unix::fs::symlink(outside.path(), root.join("linkdir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.html"), root.join("secret.html"))
            .unwrap();
        std::fs::write(root.join("index.html"), "<p>mine</p>").unwrap();
        let after = snapshot_after(root, &before);
        assert_eq!(changed_files(&before, &after), vec!["index.html"]);
        assert!(after
            .files
            .keys()
            .all(|k| !k.contains("secret") && !k.starts_with("linkdir")));
        // A path through a link (a folder swapped for one after the scan) is never hashed.
        assert!(file_hash(root, "linkdir/secret.html").is_none());
        assert!(file_hash(root, "linkdir/deep/x.html").is_none());
        assert!(file_hash(root, "secret.html").is_none());
        assert!(file_hash(root, "../secret.html").is_none());
        assert!(file_hash(root, "index.html").is_some());
    }

    #[test]
    fn snapshot_skips_heavy_folders_and_is_capped() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        for dir in [".git/objects", "node_modules/pkg", "target/debug"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            for k in 0..50 {
                std::fs::write(root.join(dir).join(format!("f{k}")), "x").unwrap();
            }
        }
        let snap = snapshot_workspace(root);
        assert!(snap.files.is_empty(), "{:?}", snap.files.keys());
        assert!(!snap.truncated);

        // A huge shared folder stops at the cap instead of stalling.
        let big = root.join("big");
        std::fs::create_dir_all(&big).unwrap();
        for k in 0..(MAX_SCAN_ENTRIES + 10) {
            std::fs::write(big.join(format!("f{k}.txt")), "").unwrap();
        }
        let snap = snapshot_workspace(root);
        assert!(snap.truncated);
        assert!(snap.files.len() <= MAX_SCAN_ENTRIES);
        assert!(snap.hashes.len() <= MAX_RACY_HASHES);
    }

    #[test]
    fn write_refusals_need_refusal_phrasing() {
        // Curly apostrophes.
        assert!(write_refusal("I can’t write to the workspace, it’s read-only for me.").is_some());
        assert!(write_refusal("I don’t have permission to create files here.").is_some());
        assert!(write_refusal("I wasn’t able to save index.html.").is_some());
        assert!(write_refusal("The write failed with EACCES (permission denied).").is_some());
        assert!(write_refusal("Unable to write index.html: blocked by policy.").is_some());
        assert!(write_refusal("Please approve the write so I can save it.").is_some());

        // About permissions, not a refusal.
        for reply in [
            "Here is your HTML permissions matrix. Admins have write access; Viewers get Permission denied.",
            "Created permissions.html: a matrix of who has write permission, with a 'grant permission' button.",
            "Viewers can't edit or create files, and Editors cannot delete them.",
            "I can't wait for you to try it! I created matrix.html.",
            "I couldn't read the date on the receipt, so I left it blank.",
            "```html\n<td>Permission denied</td><td>I don't have permission to write</td>\n```\nThat's the table.",
        ] {
            assert!(write_refusal(reply).is_none(), "{reply}");
        }
    }

    fn cfg(extra: &str) -> Config {
        serde_yaml_ng::from_str(&format!(
            "schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: {{ base_url: \"http://127.0.0.1:11434/v1\", model: m }}\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn a_small_change_to_a_page_made_here_takes_one_turn() {
        let on = cfg("");
        let made = [json!({"type": "preview", "path": "index.html", "kind": "page"})];
        let ask = |content: &str, own: bool, trace: &[Value]| {
            edits_own_page(&on, WorkflowOverride::Auto, own, true, true, content, trace)
        };
        assert!(ask("Change the letters to green.", true, &made));
        assert!(ask("Make the title bigger", true, &made));
        // Not a page Kip made here, not its own folder, not clearly an edit, or bigger work.
        assert!(!ask("Change the letters to green.", true, &[]));
        assert!(!ask("Change the letters to green.", false, &made));
        assert!(!ask("What color are the letters?", true, &made));
        assert!(!ask(
            "Add a backend API with tests for the form",
            true,
            &made
        ));
        assert!(!ask(
            &"Change the letters to green. ".repeat(20),
            true,
            &made
        ));
        // An explicit choice of workflow is kept.
        assert!(!edits_own_page(
            &on,
            WorkflowOverride::Code,
            true,
            true,
            true,
            "Change the letters to green.",
            &made
        ));
    }

    /// Receipt test, Dec 22: in a conversation's own folder, every one of these is one turn
    /// that can write the page, never the four-stage workflow. In an existing project, a
    /// coding request still runs the workflow.
    #[test]
    fn one_off_pages_in_a_chats_own_folder_are_one_turn() {
        let on = cfg("");
        let one_turn = |content: &str| {
            takes_one_turn(
                &on,
                WorkflowOverride::Auto,
                true,
                true,
                true,
                content,
                &[],
                false,
            )
        };
        for request in [
            "Make me a quick page to split this bill",
            "Make me a quick html page to split this bill",
            "I need a page to split this bill",
            "Make me a quick app to split this bill",
            "Make a web page that splits this bill up and lets me check of which items I'm paying for. If you see multiple qty of something then split into individual line items. For each item give me a slider to pick the % I owe so I can pay for a percentage of an appetizer if I want to",
            "Make me a quick age to mail page that lets me split this check up and pick the items that I am responsible to pay for if you see multiple quantity breakdown out in individual lines so I can check them individually and make it so each one has a slider from 0 to 100% so I can decide to pay for maybe half of an appetizer or whatever",
        ] {
            assert!(one_turn(request), "{request}");
        }
        // A change to the page Kip made in this chat.
        let made = [json!({"type": "preview", "path": "index.html", "kind": "page"})];
        assert!(takes_one_turn(
            &on,
            WorkflowOverride::Auto,
            true,
            true,
            true,
            "make the letters green",
            &made,
            false
        ));
        // Everyday asks are answered in the chat: no file is ordered, and the word lists can't
        // send them to the coding workflow either (bug bash review, Dec 22).
        for everyday in [
            "Make me a grocery list for tacos",
            "Make a list of three dinner ideas",
            "Fix the grammar in this sentence: me and him goes to the store",
            "Our team met on Tuesday to talk about the plan for the next quarter.\n\nCan you make this shorter?",
            "Create a reminder to check the oven in 20 minutes",
            "Make me a quick age to split this bill",
            "make the letters green",
        ] {
            assert!(!one_turn(everyday), "{everyday}");
            assert!(keeps_to_chat(WorkflowOverride::Auto, true, everyday, false), "{everyday}");
        }
        // Outside a chat's own folder the old routing stands.
        assert!(!keeps_to_chat(
            WorkflowOverride::Auto,
            false,
            "Fix the grammar in this sentence: me and him goes to the store",
            false
        ));
        // After the chat made something, a follow-up may change it: the usual routing decides.
        assert!(!keeps_to_chat(
            WorkflowOverride::Auto,
            true,
            "It should include tax and tip",
            true
        ));
        // Things to say in the chat stay chat.
        for chat in [
            "Write me a poem about the sea",
            "What's a good tip on $240?",
            "Tell me a story",
        ] {
            assert!(!one_turn(chat), "{chat}");
        }
        // Even after an earlier coding run here, a change is one turn.
        assert!(takes_one_turn(
            &on,
            WorkflowOverride::Auto,
            true,
            true,
            true,
            "Make the sliders bigger",
            &made,
            true
        ));
        // Asked for tests or work on a source file: a software build, even in its own folder.
        for build in [
            "do not break existing tests, fix the bug in src/parser.rs",
            "Fix the bug in split.js",
            "Make me a page to split this bill, with tests",
        ] {
            assert!(!one_turn(build), "{build}");
            assert!(
                !keeps_to_chat(WorkflowOverride::Auto, true, build, false),
                "{build}"
            );
        }
        // An existing project keeps the workflow for a coding request.
        assert!(!takes_one_turn(
            &on,
            WorkflowOverride::Auto,
            false,
            true,
            true,
            "Fix the bug in src/parser.rs and add a test",
            &[],
            false
        ));
        // Asked for by name, the workflow runs.
        assert!(!takes_one_turn(
            &on,
            WorkflowOverride::Code,
            true,
            true,
            true,
            "Make me a quick page to split this bill",
            &[],
            false
        ));
    }

    #[test]
    fn routing_respects_override_config_and_workspace() {
        let req = "Build a single-page HTML calculator";
        let on = cfg("");
        assert!(on.workflows.coding.single_turn_artifacts());
        assert!(takes_fast_path(
            &on,
            WorkflowOverride::Auto,
            true,
            true,
            req
        ));
        // An explicit `code` runs the full coding workflow; `chat` stays in chat.
        assert!(!takes_fast_path(
            &on,
            WorkflowOverride::Code,
            true,
            true,
            req
        ));
        assert!(!takes_fast_path(
            &on,
            WorkflowOverride::Chat,
            true,
            true,
            req
        ));
        // No workspace that can take writes, or tool sets that can't write.
        assert!(!takes_fast_path(
            &on,
            WorkflowOverride::Auto,
            false,
            true,
            req
        ));
        assert!(!takes_fast_path(
            &on,
            WorkflowOverride::Auto,
            true,
            false,
            req
        ));
        // Not an artifact request.
        assert!(!takes_fast_path(
            &on,
            WorkflowOverride::Auto,
            true,
            true,
            "Fix the bug in src/app.rs"
        ));

        let off = cfg("workflows:\n  coding:\n    single_turn_artifacts: false\n");
        assert!(!off.workflows.coding.single_turn_artifacts());
        assert!(!takes_fast_path(
            &off,
            WorkflowOverride::Auto,
            true,
            true,
            req
        ));
        let never = cfg("workflows:\n  coding:\n    enabled: never\n");
        assert!(!takes_fast_path(
            &never,
            WorkflowOverride::Auto,
            true,
            true,
            req
        ));
        let always = cfg("workflows:\n  coding:\n    enabled: always\n");
        assert!(takes_fast_path(
            &always,
            WorkflowOverride::Auto,
            true,
            true,
            req
        ));
    }
}
