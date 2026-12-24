//! The line said before long work when the agent didn't write one (shipyard-media/kip#215).
//! The agent is asked to write it (`Voice::first_line_rule`), because it knows what it's about
//! to do, but a model can start on its tools without a word. Then, once it is plainly at work,
//! planloopd says a simpler line itself, so the person is never left with only "Kip is on it".

use std::time::Duration;

/// One quick look or two gets no line: the answer is on its way.
const STEPS: usize = 3;
/// Unless they take long.
const WAIT: Duration = Duration::from_secs(5);

/// Whether an agent that has said nothing has done enough to be at work: how many steps it
/// started, and how long ago the first was.
pub fn is_due(steps: usize, since_first: Duration) -> bool {
    steps >= STEPS || (steps > 0 && since_first >= WAIT)
}

/// The line for a request, from the first tool used for it, or for a `coding` job. None when the
/// request doesn't read as English: a line in the wrong language is worse than none.
pub fn line(request: &str, first_tool: &str, coding: bool) -> Option<&'static str> {
    let words: Vec<String> = request
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    if !request.is_ascii() && request.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return None;
    }
    const ENGLISH: &[&str] = &[
        "the", "this", "that", "these", "my", "and", "what", "how", "why", "which", "is", "are",
        "it", "to", "of", "for", "with", "your", "you", "please", "can", "find", "look", "make",
        "fix", "add", "change", "check",
    ];
    if !has(ENGLISH) {
        return None;
    }
    if coding {
        return Some("I'll work on that now and tell you when it's done.");
    }
    let verb = first_tool.rsplit('.').next().unwrap_or("");
    Some(
        if first_tool.starts_with("web.") || verb.starts_with("web_") {
            "I'll look into that online and get back to you."
        } else if matches!(verb, "read" | "search" | "glob" | "grep")
            && (first_tool.starts_with("files.") || first_tool.starts_with("exeat."))
        {
            if has(&["codebase", "code", "repo", "repos", "repository", "project"]) {
                "I'll look through the code and get back to you."
            } else {
                "I'll look through the files and get back to you."
            }
        } else {
            "I'll work on that and get back to you."
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_waits_until_the_agent_is_plainly_at_work() {
        let s = Duration::from_secs;
        assert!(!is_due(0, s(60)));
        assert!(!is_due(1, s(1)));
        assert!(!is_due(2, s(4)));
        assert!(is_due(1, s(5)));
        assert!(is_due(3, s(0)));
    }

    #[test]
    fn the_line_fits_the_work() {
        let ask = "Go look at this codebase and get to know it";
        assert_eq!(
            line(ask, "files.search", false),
            Some("I'll look through the code and get back to you.")
        );
        assert_eq!(
            line("What do these letters say?", "exeat.read", false),
            Some("I'll look through the files and get back to you.")
        );
        for tool in ["web.search", "exeat.web_fetch"] {
            assert_eq!(
                line("Find me a quiet hotel", tool, false),
                Some("I'll look into that online and get back to you.")
            );
        }
        assert_eq!(
            line("Plan my week", "google.events", false),
            Some("I'll work on that and get back to you.")
        );
        assert_eq!(
            line("Make the title green", "", true),
            Some("I'll work on that now and tell you when it's done.")
        );
        // Never in the wrong language.
        assert_eq!(line("Mira este código", "files.read", false), None);
        assert_eq!(line("Busca un hotel tranquilo", "web.search", false), None);
    }
}
