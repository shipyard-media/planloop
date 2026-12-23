//! The decision step: before a message in a conversation's own folder is answered, one short
//! question picks its starting route from [`ROUTES`]. Apple's on-device model answers when
//! macOS has it (through Kip's helper, `kip-connections route`); otherwise the conversation's
//! own model answers on its own sign-in, when it is an API model. A subscription's CLI is not
//! asked: that would hold the agent up for every message.
//!
//! The answer only picks where the message starts. It never decides an approval, an explicit
//! choice by the person and work in an existing project still win, and a page or file is only
//! made when the message names one or changes one Kip made here ([`crate::artifact`]). When
//! neither model answers in time, or the answer is unclear, the fixed rules decide, so a
//! message is never lost or held up.
//!
//! A new route is one entry in [`ROUTES`] plus its test requests in `tests/routes.rs`.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::Resolved;

/// One starting route.
pub struct Route {
    pub name: &'static str,
    /// What it is for, in one line, for the model that decides.
    pub description: &'static str,
    /// Requests that belong here.
    pub examples: &'static [&'static str],
}

/// The routes, in the order they are offered.
pub const ROUTES: &[Route] = &[
    Route {
        name: "chat",
        description: "Answer in the chat: a question, advice, a list, a story, a poem, an email draft, a summary, a rewrite or anything that is just words. Tools such as reminders can still be used.",
        examples: &[
            "What's a good tip on $240?",
            "Make me a grocery list for tacos",
            "Write me a story about a whale",
            "Fix the grammar in this sentence",
        ],
    },
    Route {
        name: "one_off",
        description: "Make or change one small thing as a file: a web page or little web app in one HTML file, a picture, a chart, a document or a short script.",
        examples: &[
            "Make me a page to split this bill",
            "Make me a quick age to mail page that lets me pick my items",
            "Make the title on my page green",
        ],
    },
    Route {
        name: "software_project",
        description: "Real software work: an existing codebase, several parts, a server or a database, accounts and sync, a fix in a repository, or when the person asks for tests, a build, a refactor or a pull request.",
        examples: &[
            "Fix the failing test in src/parser.rs",
            "Add a REST API with a database to my app",
            "Build a full iOS app with accounts and sync",
        ],
    },
];

/// The route names, for answers limited to them.
pub fn names(routes: &[Route]) -> Vec<&'static str> {
    routes.iter().map(|r| r.name).collect()
}

/// What the deciding model is told: the routes, their descriptions and examples.
pub fn instructions(routes: &[Route]) -> String {
    let mut out = String::from(
        "Decide how an assistant should handle a message. Answer with one route name only.\n\n",
    );
    for r in routes {
        out.push_str(&format!("{}: {}\n", r.name, r.description));
    }
    out.push_str("\nExamples:\n");
    for r in routes {
        for e in r.examples {
            out.push_str(&format!("\"{e}\" -> {}\n", r.name));
        }
    }
    out
}

/// The question about one message, with what the conversation already has.
pub fn question(content: &str, made_page: bool, in_project: bool) -> String {
    let cut: String = content.chars().take(1500).collect();
    format!(
        "This chat {}, and it {}.\nMessage: {cut}",
        if made_page {
            "already made a page"
        } else {
            "hasn't made anything yet"
        },
        if in_project {
            "works in an existing code project"
        } else {
            "has no code project"
        },
    )
}

/// The route a model's answer names: the first route name in it, or None when it is unclear.
pub fn parse_answer<'a>(answer: &str, routes: &'a [Route]) -> Option<&'a Route> {
    let lower = answer.to_ascii_lowercase();
    routes
        .iter()
        .filter_map(|r| lower.find(r.name).map(|at| (at, r)))
        .min_by_key(|(at, _)| *at)
        .map(|(_, r)| r)
}

/// How long each decider may take before the fixed rules decide instead.
pub const APPLE_TIME_LIMIT: Duration = Duration::from_secs(3);
pub const MODEL_TIME_LIMIT: Duration = Duration::from_secs(8);

/// Who picked the route, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecidedBy {
    Apple,
    ChatModel,
    Rules,
}

/// Apple's on-device model through `kip-connections route`: the instructions, the question
/// and the names go in on stdin as JSON, `{"route": name}` comes out. None when the helper is
/// missing, Apple Intelligence is off or unavailable, or it doesn't answer in time.
pub async fn ask_apple(
    helper: &Path,
    instructions: &str,
    question: &str,
    names: &[&str],
) -> Option<String> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new(helper);
    cmd.arg("route")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let input =
        json!({"instructions": instructions, "prompt": question, "routes": names}).to_string();
    let mut stdin = child.stdin.take()?;
    let run = async move {
        stdin.write_all(input.as_bytes()).await.ok()?;
        drop(stdin);
        child.wait_with_output().await.ok()
    };
    let out = tokio::time::timeout(APPLE_TIME_LIMIT, run).await.ok()??;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    v["route"].as_str().map(str::to_string)
}

/// The conversation's own API model, asked the same question on its own sign-in. Never a
/// subscription's CLI, and never another provider.
pub async fn ask_model(
    http: &reqwest::Client,
    target: &Resolved,
    instructions: &str,
    question: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    if target.subscription_agent.is_some() {
        return None;
    }
    let messages = vec![
        json!({"role": "system", "content": instructions}),
        json!({"role": "user", "content": question}),
    ];
    let out = tokio::time::timeout(
        MODEL_TIME_LIMIT,
        crate::model::stream_chat(http, target, &messages, &[], cancel, |_| {}),
    )
    .await
    .ok()?
    .ok()?;
    Some(out.content)
}

/// The decision, and who made it in how long, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub route: &'static str,
    pub by: DecidedBy,
    pub ms: u128,
}

/// Asks Apple's model, then the conversation's own model, for the route of one message.
/// None when neither answers clearly in time.
pub async fn decide(
    helper: Option<&Path>,
    http: &reqwest::Client,
    target: Option<&Resolved>,
    content: &str,
    made_page: bool,
    in_project: bool,
    cancel: &CancellationToken,
) -> Option<Decision> {
    decide_among(
        ROUTES, helper, http, target, content, made_page, in_project, cancel,
    )
    .await
}

/// [`decide`] among the given routes (a test can offer more).
#[allow(clippy::too_many_arguments)]
pub async fn decide_among(
    routes: &[Route],
    helper: Option<&Path>,
    http: &reqwest::Client,
    target: Option<&Resolved>,
    content: &str,
    made_page: bool,
    in_project: bool,
    cancel: &CancellationToken,
) -> Option<Decision> {
    let started = Instant::now();
    let (route, by) = ask(
        helper,
        http,
        target,
        &instructions(routes),
        &question(content, made_page, in_project),
        &names(routes),
        |answer| parse_answer(answer, routes),
        cancel,
    )
    .await?;
    Some(Decision {
        route: route.name,
        by,
        ms: started.elapsed().as_millis(),
    })
}

/// The one place a small model is asked to choose: Apple's on-device model first, limited to
/// `names`, else the conversation's own API model. `parse` reads an answer, or None when it is
/// unclear and the next one is asked.
#[allow(clippy::too_many_arguments)]
pub async fn ask<T>(
    helper: Option<&Path>,
    http: &reqwest::Client,
    target: Option<&Resolved>,
    instructions: &str,
    question: &str,
    names: &[&str],
    parse: impl Fn(&str) -> Option<T>,
    cancel: &CancellationToken,
) -> Option<(T, DecidedBy)> {
    if let Some(helper) = helper {
        if let Some(answer) = ask_apple(helper, instructions, question, names).await {
            if let Some(t) = parse(&answer) {
                return Some((t, DecidedBy::Apple));
            }
        }
    }
    if let Some(target) = target {
        if let Some(answer) = ask_model(http, target, instructions, question, cancel).await {
            if let Some(t) = parse(&answer) {
                return Some((t, DecidedBy::ChatModel));
            }
        }
    }
    None
}

/// How a message in a conversation's own folder starts, from the fixed rules' answer and the
/// decision step's (when there is one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// One ordinary turn that may write the file the message names.
    OneOff,
    /// Answered in the chat, with tools, writing a file only when plainly asked.
    Chat,
    /// The usual routing decides (the coding workflow, or asking first).
    Usual,
}

/// Puts the two together. The fixed rules make a page or file only when one is named or
/// changed: the decision step can't order one that wasn't asked for, but it can say a named
/// one is real software work, and it can send an unnamed request that the word lists took for
/// coding back to the chat, or a chat-looking one on to the usual routing.
/// The start for a message: `combine`, except that "chat", from the model or the rules, doesn't
/// count when the message plainly asks to install, compile or run something. A chat turn can't
/// run anything on a Claude or other subscription plan, so it would only say what it would do.
pub fn start(rules: Start, decided: Option<&str>, content: &str) -> Start {
    if !asks_to_run(content) {
        return combine(rules, decided);
    }
    let rules = if rules == Start::Chat {
        Start::Usual
    } else {
        rules
    };
    combine(rules, decided.filter(|d| *d != "chat"))
}

/// The message asks to install, compile or run a program, a script or code.
pub fn asks_to_run(content: &str) -> bool {
    let lower = content.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '+' || c == '.' || c == '_'))
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
        .collect();
    let verb = words.iter().any(|w| {
        matches!(
            *w,
            "install"
                | "installs"
                | "compile"
                | "compiles"
                | "run"
                | "runs"
                | "execute"
                | "executes"
        )
    });
    let runnable = words.iter().any(|w| {
        matches!(
            *w,
            "program"
                | "programs"
                | "script"
                | "scripts"
                | "code"
                | "binary"
                | "command"
                | "commands"
                | "gcc"
                | "g++"
                | "clang"
                | "python"
                | "python3"
                | "node"
                | "npm"
                | "pip"
                | "cargo"
                | "make"
                | "c"
                | "c++"
                | "rust"
                | "java"
                | "go"
                | "package"
                | "pytest"
                | "tests"
                | "packages"
                | "terminal"
                | "shell"
        ) || [
            ".py", ".cpp", ".c", ".sh", ".js", ".rs", ".go", ".java", ".rb",
        ]
        .iter()
        .any(|ext| w.len() > ext.len() && w.ends_with(ext))
    });
    verb && runnable
}

pub fn combine(rules: Start, decided: Option<&str>) -> Start {
    match (rules, decided) {
        (rules, None) => rules,
        (Start::OneOff, Some("software_project")) => Start::Usual,
        (Start::OneOff, Some(_)) => Start::OneOff,
        (_, Some("chat")) => Start::Chat,
        (_, Some("software_project")) => Start::Usual,
        // A file nobody named isn't made: words go in the chat.
        (Start::Chat, Some(_)) => Start::Chat,
        (Start::Usual, Some(_)) => Start::Usual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_ask_to_run_something_is_never_just_chat() {
        for yes in [
            "Install gcc, compile and run a C++ program that prints the primes below 100",
            "In your workspace, install gcc with the system package manager. Then write primes.cpp, compile it with g++ and run it.",
            "Run a quick Python script that adds up 1 to 1000",
            "Start a new small Python project with pytest tests for it. Run the tests and tell me the result.",
            "run hello.py and tell me what it prints",
        ] {
            assert!(asks_to_run(yes), "{yes}");
            assert_eq!(start(Start::Usual, Some("chat"), yes), Start::Usual, "{yes}");
            assert_eq!(start(Start::Chat, None, yes), Start::Usual, "{yes}: the rules' chat too");
        }
        for no in [
            "Run me through the plan for Saturday",
            "Install the app on my phone, how?",
            "What's a good tip on $240?",
            "Remind me to run the dishwasher",
            "Make me a grocery list for tacos",
        ] {
            assert!(!asks_to_run(no), "{no}");
            assert_eq!(start(Start::Usual, Some("chat"), no), Start::Chat, "{no}");
        }
        // Everything else is `combine`.
        assert_eq!(
            start(Start::OneOff, Some("chat"), "Make me a page"),
            Start::OneOff
        );
        assert_eq!(
            start(Start::Usual, None, "Run a quick Python script"),
            Start::Usual
        );
    }

    #[test]
    fn the_question_and_answers_come_from_the_table() {
        let text = instructions(ROUTES);
        for r in ROUTES {
            assert!(
                text.contains(&format!("{}: {}", r.name, r.description)),
                "{}",
                r.name
            );
            for e in r.examples {
                assert!(text.contains(&format!("\"{e}\" -> {}", r.name)), "{e}");
            }
        }
        assert_eq!(names(ROUTES), ["chat", "one_off", "software_project"]);
        let q = question("Make the title green", true, false);
        assert!(
            q.contains("already made a page") && q.contains("has no code project"),
            "{q}"
        );
        assert!(q.ends_with("Message: Make the title green"));
    }

    #[test]
    fn an_answer_names_a_route_or_is_unclear() {
        let name = |a: &str| parse_answer(a, ROUTES).map(|r| r.name);
        assert_eq!(name("one_off"), Some("one_off"));
        assert_eq!(name("Route: software_project."), Some("software_project"));
        assert_eq!(
            name("chat, or maybe one_off"),
            Some("chat"),
            "the first one named"
        );
        assert_eq!(name("I am not sure"), None);
        assert_eq!(name(""), None);
    }

    #[test]
    fn the_decision_never_orders_a_file_nobody_named() {
        use Start::*;
        // Nothing decided: the fixed rules stand.
        assert_eq!(combine(OneOff, None), OneOff);
        assert_eq!(combine(Chat, None), Chat);
        // A named page stays a page, unless it's real software work.
        assert_eq!(combine(OneOff, Some("chat")), OneOff);
        assert_eq!(combine(OneOff, Some("software_project")), Usual);
        // Nothing named: never a file, but words or a build.
        assert_eq!(combine(Chat, Some("one_off")), Chat);
        assert_eq!(combine(Chat, Some("software_project")), Usual);
        assert_eq!(combine(Usual, Some("chat")), Chat);
        assert_eq!(combine(Usual, Some("one_off")), Usual);
    }
}
