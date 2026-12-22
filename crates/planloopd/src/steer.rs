//! Pure, deterministic mid-run message triage (`auto` / `steer` / `interrupt` / `queue`).
//!
//! Zero I/O, zero allocations beyond small normalized strings, and sub-microsecond execution
//! so `POST /v1/conversations/{id}/messages` stays well under the 50ms latency budget.

/// Explicit caller override for how a message interacts with an active run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Auto,
    Steer,
    Interrupt,
    Queue,
}

impl Mode {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("auto") => Ok(Self::Auto),
            Some("steer") => Ok(Self::Steer),
            Some("interrupt") => Ok(Self::Interrupt),
            Some("queue") => Ok(Self::Queue),
            Some(other) => Err(format!(
                "invalid `mode` value `{other}`; expected \"auto\", \"steer\", \"interrupt\", or \"queue\""
            )),
        }
    }
}

/// Execution backend currently running in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    DirectToolLoop,
    CodingWorkflow,
    SubscriptionCli,
    Starting,
}

/// Resulting disposition for a submitted message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Started,
    Steered,
    Interrupted,
    Stopped,
    Queued,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Steered => "steered",
            Self::Interrupted => "interrupted",
            Self::Stopped => "stopped",
            Self::Queued => "queued",
        }
    }
}

const STOP_LEXICON: &[&str] = &[
    "stop",
    "stop it",
    "stop that",
    "stop running",
    "stop this",
    "cancel",
    "cancel it",
    "cancel that",
    "cancel run",
    "cancel this",
    "abort",
    "halt",
    "nevermind",
    "never mind",
    "nvm",
    "forget it",
    "quit",
    "enough",
];

const POLITE_FILLERS: &[&str] = &[
    "please",
    "now",
    "right now",
    "actually",
    "just",
    "thanks",
    "thank you",
    "ok",
    "okay",
    "hey",
];

fn normalize_stop_candidate(content: &str) -> String {
    let trimmed = content.trim();
    let no_punct = trimmed
        .trim_matches(|c: char| matches!(c, '!' | '.' | '?' | ',' | ';' | ':' | '"' | '\'' | '`'))
        .trim();
    let lower = no_punct.to_ascii_lowercase();
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strips leading filler only on a word boundary ("okay stop" strips "okay", not "ok").
fn strip_filler_prefix(norm: &str, filler: &str) -> Option<String> {
    let rest = norm.strip_prefix(filler)?;
    if !(rest.is_empty() || rest.starts_with([' ', ',', ':'])) {
        return None;
    }
    Some(rest.trim_start_matches([' ', ',', ':']).trim().to_string())
}

/// Strips trailing filler only on a word boundary.
fn strip_filler_suffix(norm: &str, filler: &str) -> Option<String> {
    let rest = norm.strip_suffix(filler)?;
    if !(rest.is_empty() || rest.ends_with([' ', ',', ':'])) {
        return None;
    }
    Some(rest.trim_end_matches([' ', ',', ':']).trim().to_string())
}

/// True when `content` is a bare stop/cancel imperative (no attachments, <= 60 chars, no
/// compound pivot or object clause).
pub fn is_stop_phrase(content: &str, has_attachments: bool) -> bool {
    if has_attachments {
        return false;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 60 {
        return false;
    }
    let mut norm = normalize_stop_candidate(trimmed);
    if norm.is_empty() {
        return false;
    }
    // Strip at most two leading/trailing polite fillers so "cancel please" or
    // "please stop running now" matches, while compound directives do not.
    // Longest fillers first so "right now" is stripped whole, not just "now".
    let mut fillers: Vec<&str> = POLITE_FILLERS.to_vec();
    fillers.sort_by_key(|f| std::cmp::Reverse(f.len()));
    for _ in 0..3 {
        let mut changed = false;
        for filler in fillers.iter().copied() {
            if let Some(rest) = strip_filler_prefix(&norm, filler) {
                if !rest.is_empty() {
                    norm = rest;
                    changed = true;
                    break;
                }
            }
            if let Some(rest) = strip_filler_suffix(&norm, filler) {
                if !rest.is_empty() {
                    norm = rest;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    // Fillers such as "just" alone do not make a statement a stop command:
    // "just enough" is not "enough".
    if norm.starts_with("enough") && normalize_stop_candidate(trimmed).starts_with("just ") {
        return false;
    }
    STOP_LEXICON.contains(&norm.as_str())
}

fn is_deferral_phrase(lower: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "after that",
        "afterwards",
        "after this finishes",
        "after this run",
        "when you're done",
        "when youre done",
        "when you finish",
        "when finished",
        "once you're done",
        "once youre done",
        "once done",
        "next,",
        "next:",
        "next task",
        "separately",
        "on a separate",
        "another task",
        "new task",
        "later,",
        "queue this",
    ];
    PREFIXES.iter().any(|p| lower.starts_with(p))
        || lower.contains("when you're done,")
        || lower.contains("when you are done,")
        || lower.contains("after that,")
}

fn is_hard_redirect(lower: &str) -> bool {
    const HARD_PREFIXES: &[&str] = &[
        "scratch that",
        "ignore that",
        "forget that",
        "disregard that",
        "start over",
        "hold on, instead",
        "hold on instead",
        "switch to ",
    ];
    // Only when the message opens with the redirect (after optional lead-ins), so
    // "don't forget that we need tests" or "also let it switch to dark mode" stays a steer.
    let mut head: &str = lower;
    loop {
        let before = head;
        for lead in ["please ", "ok ", "okay ", "hey ", "actually ", "actually, "] {
            if let Some(rest) = head.strip_prefix(lead) {
                head = rest.trim_start();
            }
        }
        if head == before {
            break;
        }
    }
    if HARD_PREFIXES.iter().any(|p| head.starts_with(p)) {
        return true;
    }
    // Compound stop/nevermind pivots: "stop using regex and use a parser",
    // "nevermind that, build X instead".
    if (lower.starts_with("stop ")
        || lower.starts_with("cancel ")
        || lower.starts_with("nevermind ")
        || lower.starts_with("never mind ")
        || lower.starts_with("forget "))
        && (lower.contains(" and ")
            || lower.contains(" instead")
            || lower.contains(", use ")
            || lower.contains(", do ")
            || lower.contains(", build ")
            || lower.contains(", make ")
            || lower.contains(", try "))
    {
        return true;
    }
    false
}

fn is_correction_or_pivot(lower: &str) -> bool {
    const MARKERS: &[&str] = &[
        "wait, actually",
        "wait actually",
        "actually,",
        "actually use ",
        "actually make ",
        "actually do ",
        "no, use ",
        "no use ",
        "no, make ",
        "no, do ",
        "instead of ",
        "instead,",
        "hold on,",
        "don't use ",
        "dont use ",
        "do not use ",
        "rather than ",
    ];
    MARKERS
        .iter()
        .any(|m| lower.starts_with(m) || lower.contains(m))
        || lower.ends_with(" instead")
        || lower.ends_with(" instead.")
        || lower.ends_with(" instead!")
}

fn is_machine_command(trimmed: &str) -> bool {
    !trimmed.contains(char::is_whitespace)
        && trimmed.split_once(':').is_some_and(|(prefix, rest)| {
            prefix.len() >= 2
                && !rest.is_empty()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Deterministic triage of an incoming user message.
///
/// - When no run is active (`active == None`), returns `Disposition::Started` for all modes.
/// - `active` carries `(run_state, backend)` where `run_state` is `"running"` or `"cancelling"`.
pub fn classify(
    content: &str,
    has_attachments: bool,
    active: Option<(&str, ActiveBackend)>,
    mode: Mode,
) -> Disposition {
    let Some((run_state, backend)) = active else {
        return Disposition::Started;
    };
    let trimmed = content.trim();
    let lower = trimmed.to_ascii_lowercase();

    if run_state == "cancelling" {
        if mode == Mode::Auto && is_stop_phrase(trimmed, has_attachments) {
            return Disposition::Stopped;
        }
        if mode == Mode::Interrupt || (mode == Mode::Auto && is_hard_redirect(&lower)) {
            return Disposition::Interrupted;
        }
        return Disposition::Queued;
    }

    match mode {
        Mode::Steer => Disposition::Steered,
        Mode::Interrupt => Disposition::Interrupted,
        Mode::Queue => Disposition::Queued,
        Mode::Auto => {
            if is_stop_phrase(trimmed, has_attachments) {
                return Disposition::Stopped;
            }
            if is_deferral_phrase(&lower) {
                return Disposition::Queued;
            }
            if is_hard_redirect(&lower) {
                return Disposition::Interrupted;
            }
            if is_correction_or_pivot(&lower) {
                return if backend == ActiveBackend::SubscriptionCli {
                    Disposition::Interrupted
                } else {
                    Disposition::Steered
                };
            }
            if is_machine_command(trimmed) {
                return Disposition::Queued;
            }
            if backend == ActiveBackend::CodingWorkflow
                && trimmed.chars().count() > 240
                && has_attachments
            {
                return Disposition::Queued;
            }
            Disposition::Steered
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_conversation_always_starts_regardless_of_mode() {
        for mode in [Mode::Auto, Mode::Steer, Mode::Interrupt, Mode::Queue] {
            assert_eq!(classify("stop", false, None, mode), Disposition::Started);
            assert_eq!(
                classify("after that, check CI", false, None, mode),
                Disposition::Started
            );
        }
    }

    #[test]
    fn stop_phrases_and_false_positive_guards() {
        for phrase in [
            "stop",
            "Stop!",
            "cancel please",
            "please stop running now",
            "nvm",
            "never mind, thanks",
            "abort",
            "halt",
            "forget it.",
            "quit",
            "enough",
        ] {
            assert!(is_stop_phrase(phrase, false), "expected stop: {phrase}");
            assert_eq!(
                classify(
                    phrase,
                    false,
                    Some(("running", ActiveBackend::DirectToolLoop)),
                    Mode::Auto
                ),
                Disposition::Stopped,
                "{phrase}"
            );
        }

        // Attachments preclude bare stop.
        assert!(!is_stop_phrase("stop", true));

        // Compound directives with a pivot or object clause must NOT classify as bare stop.
        for non_stop in [
            "stop using regex and use a parser",
            "nevermind that, build X instead",
            "cancel the migration and keep sqlite",
            "stop after finishing tests",
        ] {
            assert!(
                !is_stop_phrase(non_stop, false),
                "false positive stop: {non_stop}"
            );
            assert_ne!(
                classify(
                    non_stop,
                    false,
                    Some(("running", ActiveBackend::DirectToolLoop)),
                    Mode::Auto
                ),
                Disposition::Stopped,
                "{non_stop}"
            );
        }
    }

    #[test]
    fn redirect_and_correction_phrases_respect_backend() {
        // Correction phrase steers live backends, interrupts one-shot SubscriptionCli.
        assert_eq!(
            classify(
                "wait, actually use Postgres",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Auto
            ),
            Disposition::Steered
        );
        assert_eq!(
            classify(
                "wait, actually use Postgres",
                false,
                Some(("running", ActiveBackend::CodingWorkflow)),
                Mode::Auto
            ),
            Disposition::Steered
        );
        assert_eq!(
            classify(
                "wait, actually use Postgres",
                false,
                Some(("running", ActiveBackend::SubscriptionCli)),
                Mode::Auto
            ),
            Disposition::Interrupted
        );

        // Hard redirect interrupts across all backends.
        for hard in [
            "scratch that, write it in Go",
            "ignore that and check main.rs",
            "stop using regex and use a parser",
            "switch to sqlite instead",
        ] {
            assert_eq!(
                classify(
                    hard,
                    false,
                    Some(("running", ActiveBackend::DirectToolLoop)),
                    Mode::Auto
                ),
                Disposition::Interrupted,
                "{hard}"
            );
        }
    }

    #[test]
    fn deferral_and_explicit_modes_work() {
        assert_eq!(
            classify(
                "after that, check CI",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Auto
            ),
            Disposition::Queued
        );
        assert_eq!(
            classify(
                "when you're done, run tests",
                false,
                Some(("running", ActiveBackend::CodingWorkflow)),
                Mode::Auto
            ),
            Disposition::Queued
        );
        assert_eq!(
            classify(
                "ECHO:second",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Auto
            ),
            Disposition::Queued
        );

        // Explicit overrides always win while running.
        assert_eq!(
            classify(
                "stop",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Queue
            ),
            Disposition::Queued
        );
        assert_eq!(
            classify(
                "after that, check CI",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Steer
            ),
            Disposition::Steered
        );
        assert_eq!(
            classify(
                "also add tests",
                false,
                Some(("running", ActiveBackend::DirectToolLoop)),
                Mode::Interrupt
            ),
            Disposition::Interrupted
        );
    }

    #[test]
    fn mode_parse_validates() {
        assert_eq!(Mode::parse(None).unwrap(), Mode::Auto);
        assert_eq!(Mode::parse(Some("auto")).unwrap(), Mode::Auto);
        assert_eq!(Mode::parse(Some("steer")).unwrap(), Mode::Steer);
        assert_eq!(Mode::parse(Some("interrupt")).unwrap(), Mode::Interrupt);
        assert_eq!(Mode::parse(Some("queue")).unwrap(), Mode::Queue);
        assert!(Mode::parse(Some("invalid")).is_err());
    }
}

#[cfg(test)]
mod triage_review_tests {
    use super::*;

    #[test]
    fn filler_stripping_respects_word_boundaries() {
        for p in [
            "okay stop",
            "stop right now",
            "ok cancel please",
            "please stop running now",
        ] {
            assert!(is_stop_phrase(p, false), "{p}");
        }
        assert!(!is_stop_phrase("just enough", false));
        assert!(is_stop_phrase("enough", false));
    }

    #[test]
    fn hard_redirects_only_when_message_opens_with_them() {
        let active = Some(("running", ActiveBackend::DirectToolLoop));
        for p in [
            "don't forget that we need tests",
            "also let it switch to dark mode",
            "don't ignore that warning",
        ] {
            assert_ne!(
                classify(p, false, active, Mode::Auto),
                Disposition::Interrupted,
                "{p}"
            );
        }
        for p in [
            "scratch that, use tabs",
            "please start over",
            "forget that, use a parser",
        ] {
            assert_eq!(
                classify(p, false, active, Mode::Auto),
                Disposition::Interrupted,
                "{p}"
            );
        }
    }
}
