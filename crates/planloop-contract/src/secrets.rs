//! A cheap tripwire, not a vault: refuse to write things that look like real keys.
//! Planloop never holds real keys (exeat does), so any hit in a trace, plan or config is a bug.
//!
//! One rule set shared with Musterbook, tested by the same fixture file
//! (`contract/fixtures/secrets/cases.json`). Allowed on purpose: `exeat-placeholder-…`
//! tokens, exactly the three exeat egress placeholders (`exeat-egress-{anthropic,openai,xai}-placeholder`)
//! and 1Password references (`op://vault/item/field`), which name a secret without
//! containing it. A real key on the same line as either is still flagged.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

struct Rule {
    kind: &'static str,
    re: Regex,
}

fn rules() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        [
            (
                "private key block",
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY( BLOCK)?-----",
            ),
            ("AWS access key id", r"\b(AKIA|ASIA)[0-9A-Z]{16}\b"),
            ("Anthropic key", r"\bsk-ant-[A-Za-z0-9_-]{16,}"),
            (
                "OpenAI-style key",
                r"\bsk-(proj-|live-|svcacct-)?[A-Za-z0-9_-]{24,}",
            ),
            (
                "GitHub token",
                r"\b(gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,})",
            ),
            ("Slack token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
            ("Google API key", r"\bAIza[0-9A-Za-z_-]{30,}"),
            ("Stripe key", r"\b[rs]k_(live|test)_[0-9A-Za-z]{16,}"),
            ("xAI key", r"\bxai-[A-Za-z0-9]{32,}"),
            (
                "JWT",
                r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            ),
            ("bearer token", r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{20,}"),
            (
                "credentials in a URL",
                r"(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@]+:[^\s/@]{4,}@",
            ),
        ]
        .into_iter()
        .map(|(kind, p)| Rule {
            kind,
            re: Regex::new(p).expect("valid secret regex"),
        })
        .collect()
    })
}

fn allowed_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // op:// references and exeat placeholders: blanked out before the rules run.
    // The three exeat egress placeholders (E1) are handled in `blank_egress`, as exact tokens.
    R.get_or_init(|| {
        Regex::new(r#"op://[^\s)\]`'"]+|exeat-placeholder-[A-Za-z0-9_-]+"#).expect("valid regex")
    })
}

fn assignment_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?i)\b(api[_-]?key|secret(?:[_-]?key)?|token|passw(?:or)?d|passwd|private[_-]?key|client[_-]?secret|auth[_-]?token|access[_-]?key)\b["']?\s*[:=]\s*["']?([A-Za-z0-9/+_.=~!@#$%^&*-]{10,})"#,
        )
        .expect("valid assignment regex")
    })
}

fn entropy(s: &str) -> f64 {
    let mut counts = std::collections::HashMap::new();
    for c in s.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
    }
    let n = s.chars().count() as f64;
    counts
        .values()
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

fn looks_placeholder(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    [
        "placeholder",
        "example",
        "your_",
        "your-",
        "xxxx",
        "changeme",
        "redacted",
    ]
    .iter()
    .any(|w| l.contains(w))
        || l.starts_with('<')
        || l.starts_with("${")
        || l.starts_with("$(")
        || l.chars().all(|c| c == '*' || c == '.' || c == 'x')
}

/// `NAME=value` credential assignments whose value looks real. Returns the value ranges.
fn assignment_hits(line: &str) -> Vec<std::ops::Range<usize>> {
    assignment_re()
        .captures_iter(line)
        .filter_map(|cap| {
            let m = cap.get(2)?;
            let v = m.as_str();
            let real = v.chars().any(|c| c.is_ascii_digit())
                && v.chars().any(|c| c.is_ascii_alphabetic())
                && !looks_placeholder(v)
                && entropy(v) >= 3.0;
            real.then(|| m.range())
        })
        .collect()
}

/// Blank out allowed references, keeping byte offsets.
fn blank_allowed(line: &str) -> String {
    blank_egress(&allowed_re().replace_all(line, |c: &regex::Captures| " ".repeat(c[0].len())))
}

/// The exact stand-ins exeat's egress (E1) wants a client to send in place of a provider key.
const EGRESS_PLACEHOLDERS: [&str; 3] = [
    "exeat-egress-anthropic-placeholder",
    "exeat-egress-openai-placeholder",
    "exeat-egress-xai-placeholder",
];

/// Blank a whole whitespace-delimited token that is one of the three egress placeholders. A
/// longer token (a suffix, a prefix, `key=placeholder`) is not exempt, and the rest of the line
/// is still scanned, so a real key beside one is caught. Same rule as Musterbook's `redact`.
fn blank_egress(line: &str) -> String {
    if !line.contains("exeat-egress-") {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut start = 0;
    let flush = |out: &mut String, token: &str| {
        if EGRESS_PLACEHOLDERS.contains(&token) {
            out.push_str(&" ".repeat(token.len()));
        } else {
            out.push_str(token);
        }
    };
    for (i, c) in line.char_indices() {
        if c.is_whitespace() {
            flush(&mut out, &line[start..i]);
            out.push(c);
            start = i + c.len_utf8();
        }
    }
    flush(&mut out, &line[start..]);
    out
}

/// Returns a short description of the first suspicious thing in `s`, never the text itself.
pub fn find_secret(s: &str) -> Option<String> {
    for raw in s.lines() {
        let line = blank_allowed(raw);
        if let Some(r) = rules().iter().find(|r| r.re.is_match(&line)) {
            return Some(format!("a {}", r.kind));
        }
        if !assignment_hits(&line).is_empty() {
            return Some("a credential assignment (NAME=value)".into());
        }
    }
    None
}

/// A PEM private-key marker found in text: byte span `[start..end]`, whether it opens a
/// block, and its normalized label (e.g. `RSA PRIVATE KEY`).
struct PemMarker {
    start: usize,
    end: usize,
    begin: bool,
    label: String,
}

fn is_pem_label_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-'
}

fn normalize_private_key_label(raw: &str) -> Option<String> {
    if !raw.bytes().all(is_pem_label_char) {
        return None;
    }
    let norm = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    norm.contains("PRIVATE KEY").then_some(norm)
}

/// Find the first PEM private-key marker (`-----BEGIN ...-----` or `-----END ...-----`)
/// at or after `from`, scanning in linear time. A marker never spans a newline. Returns
/// `(marker, true)` for a complete private-key marker, or `(marker, false)` when an
/// incomplete `-----BEGIN ` / `-----END ` marker with valid label characters reaches EOF.
fn next_pem_marker(s: &str, from: usize) -> Option<(PemMarker, bool)> {
    let bytes = s.as_bytes();
    let mut pos = from;
    let mut cached_line_end = 0usize;
    while let Some(rel) = s[pos..].find("-----") {
        let mut dash_end = pos + rel + 5;
        while dash_end < bytes.len() && bytes[dash_end] == b'-' {
            dash_end += 1;
        }
        let start = dash_end - 5;
        let after = &s[dash_end..];
        let begin = if after.starts_with("BEGIN ") {
            true
        } else if after.starts_with("END ") {
            false
        } else {
            pos = dash_end;
            continue;
        };
        let head_len = if begin { 6 } else { 4 };
        let body = dash_end + head_len;
        if body > cached_line_end {
            cached_line_end = s[body..].find(['\n', '\r']).map_or(s.len(), |i| body + i);
        }
        let line_end = cached_line_end;
        if let Some(c) = s[body..line_end].find("-----") {
            let raw_label = &s[body..body + c];
            let end = body + c + 5;
            if let Some(label) = normalize_private_key_label(raw_label) {
                return Some((
                    PemMarker {
                        start,
                        end,
                        begin,
                        label,
                    },
                    true,
                ));
            }
            // Advance to `body` (not `end`) so the closing dashes can still open an
            // immediately following `-----BEGIN ` or `-----END ` marker.
            pos = body;
        } else if line_end == s.len() && s[body..].bytes().all(is_pem_label_char) {
            return Some((
                PemMarker {
                    start,
                    end: s.len(),
                    begin,
                    label: s[body..].trim().to_string(),
                },
                false,
            ));
        } else {
            pos = body;
        }
    }
    None
}

/// Earliest byte offset at or after `floor` where a trailing partial `-----BEGIN ` or
/// `-----END ` introducer begins, or `s.len()` when none is present.
fn trailing_partial_pem_start(s: &str, floor: usize) -> usize {
    let tail = &s[floor..];
    let mut hold = s.len();
    for marker in ["-----BEGIN ", "-----END "] {
        let max_k = tail.len().min(marker.len() - 1);
        for k in (1..=max_k).rev() {
            if tail.ends_with(&marker[..k]) {
                hold = hold.min(s.len() - k);
                break;
            }
        }
    }
    hold
}

/// Byte offset up to which no PEM private-key block is still open and no trailing partial
/// marker has begun. Used by streaming sanitizers to hold back incomplete private-key blocks
/// without leaking their body.
pub fn pem_complete_prefix_end(s: &str) -> usize {
    let mut pos = 0;
    while let Some((m, complete)) = next_pem_marker(s, pos) {
        if !complete {
            return m.start;
        }
        if !m.begin {
            pos = m.end;
            continue;
        }
        let mut scan = m.end;
        let mut closed = None;
        while let Some((e, e_complete)) = next_pem_marker(s, scan) {
            if !e_complete {
                break;
            }
            if !e.begin && e.label == m.label {
                closed = Some(e.end);
                break;
            }
            scan = e.end;
        }
        match closed {
            Some(c) => pos = c,
            None => return m.start,
        }
    }
    trailing_partial_pem_start(s, pos)
}

/// Whether appending `rest` to `fed` encounters a PEM private-key END marker (complete,
/// split across the `fed`/`rest` boundary, or incomplete at the end of `rest`) when no
/// private-key block with a matching BEGIN is open.
pub fn pem_append_has_orphan_end(fed: &str, rest: &str) -> bool {
    let mut open: Option<String> = None;
    let mut pos = 0;
    let mut boundary_start = None;
    while let Some((m, complete)) = next_pem_marker(fed, pos) {
        if !complete {
            boundary_start = Some(m.start);
            break;
        }
        match &open {
            None if m.begin => open = Some(m.label),
            Some(l) if !m.begin && *l == m.label => open = None,
            _ => {}
        }
        pos = m.end;
    }
    let tail_start = boundary_start.unwrap_or_else(|| trailing_partial_pem_start(fed, pos));

    let stitched;
    let scan_str: &str = if tail_start < fed.len() {
        stitched = format!("{}{rest}", &fed[tail_start..]);
        &stitched
    } else {
        rest
    };

    let mut pos = 0;
    while let Some((m, complete)) = next_pem_marker(scan_str, pos) {
        if !complete {
            return !m.begin && open.is_none();
        }
        match &open {
            None if m.begin => open = Some(m.label),
            None => return true,
            Some(l) if !m.begin && *l == m.label => open = None,
            _ => {}
        }
        pos = m.end;
    }
    false
}

/// Replace every PEM private-key block with the redaction marker. A block runs from its
/// BEGIN marker through the END marker with the same label (an END marker for a different key
/// type inside the block does not end it), or to the end of the text when no matching END
/// follows. Markers are found by byte offset, so several markers on one line are all seen.
/// The line rules below only match the BEGIN line, which would leave the key body.
fn redact_private_key_blocks(s: &str) -> String {
    if !s.contains("PRIVATE KEY") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut pos = 0;
    while let Some((m, complete)) = next_pem_marker(s, pos) {
        if !complete {
            break;
        }
        if !m.begin {
            pos = m.end;
            continue;
        }
        out.push_str(&s[copied..m.start]);
        out.push_str("[redacted]");
        let mut scan = m.end;
        let mut end_of_block = s.len();
        while let Some((e, e_complete)) = next_pem_marker(s, scan) {
            if !e_complete {
                break;
            }
            if !e.begin && e.label == m.label {
                end_of_block = e.end;
                break;
            }
            scan = e.end;
        }
        copied = end_of_block;
        pos = end_of_block;
        if end_of_block == s.len() {
            break;
        }
    }
    out.push_str(&s[copied..]);
    out
}

/// Replace everything `find_secret` would flag with `[redacted]`, leaving op:// references,
/// placeholders and the rest of the text alone. Used before anything a person or a model
/// typed is written to a trace or sent to a model. A PEM private-key block is replaced whole,
/// body included.
pub fn redact_secrets(s: &str) -> String {
    let blocks = redact_private_key_blocks(s);
    let s: &str = &blocks;
    if find_secret(s).is_none() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for (i, raw) in s.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let blanked = blank_allowed(raw);
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for r in rules() {
            for m in r.re.find_iter(&blanked) {
                // keep a "Bearer " prefix readable
                let mut range = m.range();
                if r.kind == "bearer token" {
                    if let Some(sp) = blanked[range.clone()].rfind(char::is_whitespace) {
                        let sep_len = blanked[range.start + sp..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                        range.start += sp + sep_len;
                    }
                }
                ranges.push(range);
            }
        }
        ranges.extend(assignment_hits(&blanked));
        ranges.sort_by_key(|r| r.start);
        let mut pos = 0;
        for r in ranges {
            if r.start < pos {
                if r.end > pos {
                    pos = r.end;
                }
                continue;
            }
            out.push_str(&raw[pos..r.start]);
            out.push_str("[redacted]");
            pos = r.end;
        }
        out.push_str(&raw[pos..]);
    }
    out
}

/// Walk every string value and object key in a JSON value.
pub fn scan_value_for_secrets(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => find_secret(s),
        Value::Array(a) => a.iter().find_map(scan_value_for_secrets),
        Value::Object(m) => m
            .iter()
            .find_map(|(k, v)| find_secret(k).or_else(|| scan_value_for_secrets(v))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn exeat_egress_placeholders_are_allowed_exactly() {
        for p in ["anthropic", "openai", "xai"] {
            let v = format!("exeat-egress-{p}-placeholder");
            assert_eq!(find_secret(&format!("Authorization: Bearer {v}")), None);
            assert_eq!(find_secret(&format!("x-api-key: {v}")), None);
            assert_eq!(find_secret(&format!("api_key={v}")), None);
        }
        // exact whitespace-delimited tokens only: a longer token is not exempt
        let xai = "exeat-egress-xai-placeholder";
        assert_eq!(
            blank_egress(&format!("a {xai} {xai}\tb")),
            format!("a {sp} {sp}\tb", sp = " ".repeat(xai.len()))
        );
        assert_eq!(
            blank_egress("exeat-egress-xai-placeholder."),
            "exeat-egress-xai-placeholder."
        );
        assert_eq!(
            blank_egress("x-exeat-egress-xai-placeholder"),
            "x-exeat-egress-xai-placeholder"
        );
        // look-alikes are not exempt
        assert!(find_secret("Authorization: Bearer exeat-egress-mistral-placeholder").is_some());
        assert!(
            find_secret("Authorization: Bearer exeat-egress-openai-placeholderX9k2Lm4Q").is_some()
        );
        // a real key next to a placeholder is still caught
        let real = format!("sk-ant-api03-{}", "ABCDEFGHIJKLMNOPQRSTUVWX");
        assert!(find_secret(&format!(
            "x-api-key: exeat-egress-anthropic-placeholder {real}"
        ))
        .is_some());
    }

    use super::*;

    fn k(a: &str, b: &str) -> String {
        format!("{a}{b}")
    }

    #[test]
    fn flags_keys_not_placeholders() {
        assert!(
            find_secret(&k("x-api-key: sk-ant-", "api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ")).is_some()
        );
        assert!(find_secret(&k("Bearer abcdefghijklmnop", "qrstuvwxyz0123")).is_some());
        assert!(find_secret("Bearer exeat-placeholder-anthropic-0001").is_none());
        assert!(find_secret("the task-list skill is fine; sk-short").is_none());
        assert!(find_secret("api_key = op://Personal/OpenAI/credential").is_none());
    }

    #[test]
    fn description_never_echoes_the_token() {
        let d = find_secret(&k("sk-ant-", "api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ")).unwrap();
        assert!(!d.contains("ABCDEF"));
    }

    #[test]
    fn redacts_in_place() {
        let r = redact_secrets(&k(
            "key sk-ant-api03-ABCDEFGHIJKLMNOP",
            "QRSTUVWXYZ and Bearer abcdefghijklmnopqrstuvwxyz0123 ok",
        ));
        assert_eq!(r, "key [redacted] and Bearer [redacted] ok");
        let r = redact_secrets(&k(
            &k("see op://Personal/x/y and API_", "KEY="),
            "a8Fk29xQzLm4Rt7Vb3Nc\nnext",
        ));
        assert_eq!(r, "see op://Personal/x/y and API_KEY=[redacted]\nnext");
        let r = redact_secrets(&k("postgres://app:", "hunter2hunter2@db.example.com/x"));
        assert!(find_secret(&r).is_none(), "{r}");
        assert_eq!(redact_secrets("nothing here"), "nothing here");
    }
}

#[cfg(test)]
mod private_key_block_tests {
    use super::*;

    #[test]
    fn a_private_key_block_is_redacted_whole_body_included() {
        let d = "-----";
        let pem = format!("before\n{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBBCCCCDDDD\nEEEEFFFFGGGGHHHH\n{d}END RSA PRIVATE KEY{d}\nafter");
        assert_eq!(redact_secrets(&pem), "before\n[redacted]\nafter");
        let open = format!("x\n{d}BEGIN OPENSSH PRIVATE KEY{d}\nAAAABBBB\nCCCC");
        assert_eq!(redact_secrets(&open), "x\n[redacted]");
        assert_eq!(redact_secrets("no keys here"), "no keys here");
    }

    #[test]
    fn mismatched_end_label_keeps_redacting_and_bearer_nbsp_does_not_panic() {
        let d = "-----";
        let pem = format!("{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBBCCCCDDDD\n{d}END EC PRIVATE KEY{d}\nEEEEFFFFGGGGHHHH\n{d}END RSA PRIVATE KEY{d}\n");
        assert_eq!(redact_secrets(&pem), "[redacted]\n");
        let two =
            format!("{pem}mid\n{d}BEGIN EC PRIVATE KEY{d}\nQQQQ\n{d}END EC PRIVATE KEY{d}\nend");
        assert_eq!(redact_secrets(&two), "[redacted]\nmid\n[redacted]\nend");
        let r = redact_secrets("Bearer\u{a0}abcdefghijklmnopqrstuvwxyz0123 ");
        assert!(!r.contains("abcdefghijklmnop"), "{r:?}");
        let r = redact_secrets("Bearer\u{3000}abcdefghijklmnopqrstuvwxyz0123 ok");
        assert!(!r.contains("abcdefghijklmnop"), "{r:?}");
    }

    #[test]
    fn pem_markers_with_trailing_text_are_redacted_whole() {
        let d = "-----";
        let pem = format!("{d}BEGIN RSA PRIVATE KEY{d} [captured]\nAAAABBBBCCCCDDDD\n{d}END RSA PRIVATE KEY{d}\nafter\n");
        let r = redact_secrets(&pem);
        assert!(!r.contains("AAAABBBB"), "{r:?}");
        let pem2 = format!("{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBBCCCCDDDD\n{d}END RSA PRIVATE KEY{d} [done]\nafter\n");
        let r = redact_secrets(&pem2);
        assert!(!r.contains("AAAABBBB"), "{r:?}");
        assert!(r.contains("after"), "{r:?}");
    }

    #[test]
    fn multiple_pem_markers_on_same_line_are_all_redacted() {
        let d = "-----";
        // Blocker 3: second BEGIN on the same line as a matching END.
        let both = format!(
            "{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBBCCCCDDDD\n{d}END RSA PRIVATE KEY{d} [done] {d}BEGIN EC PRIVATE KEY{d}\nEEEEFFFFGGGGHHHH\n{d}END EC PRIVATE KEY{d}\nafter\n"
        );
        assert_eq!(
            redact_secrets(&both),
            "[redacted] [done] [redacted]\nafter\n"
        );

        // BEGIN and END on the same line.
        let single_line = format!(
            "before {d}BEGIN RSA PRIVATE KEY{d}AAAABBBBCCCCDDDD{d}END RSA PRIVATE KEY{d} after\n"
        );
        assert_eq!(redact_secrets(&single_line), "before [redacted] after\n");

        // END immediately followed by BEGIN with zero whitespace.
        let adjacent = format!(
            "{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBB\n{d}END RSA PRIVATE KEY{d}{d}BEGIN EC PRIVATE KEY{d}\nEEEEFFFF\n{d}END EC PRIVATE KEY{d}\nafter\n"
        );
        assert_eq!(redact_secrets(&adjacent), "[redacted][redacted]\nafter\n");

        // Unclosed second BEGIN on the same line as a matching END redacts to EOF.
        let unclosed_second = format!(
            "{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBB\n{d}END RSA PRIVATE KEY{d} [done] {d}BEGIN EC PRIVATE KEY{d}\nEEEEFFFF\n"
        );
        assert_eq!(
            redact_secrets(&unclosed_second),
            "[redacted] [done] [redacted]"
        );
    }

    #[test]
    fn unclosed_non_pem_banner_never_spans_newlines_or_stalls_stream() {
        let d = "-----";
        let prose_then_key = format!(
            "note {d}BEGIN RSA PRIVATE KEY\nplain text\n{d}BEGIN EC PRIVATE KEY{d}\nEEEEFFFF\n{d}END EC PRIVATE KEY{d}\nafter\n"
        );
        let r = redact_secrets(&prose_then_key);
        assert!(!r.contains("EEEEFFFF"), "{r:?}");
        assert!(r.contains("plain text\n[redacted]\nafter\n"), "{r:?}");

        let prose_only = format!("note {d}BEGIN example\nhello world\n");
        assert_eq!(pem_complete_prefix_end(&prose_only), prose_only.len());

        // Closing dashes of a complete END marker must not be mistaken for a trailing partial.
        let exact = format!("{d}BEGIN RSA PRIVATE KEY{d}\nAAA\n{d}END RSA PRIVATE KEY{d}");
        assert_eq!(pem_complete_prefix_end(&exact), exact.len());
        let with_partial = format!("{exact} --");
        assert_eq!(pem_complete_prefix_end(&with_partial), exact.len() + 1);
    }

    #[test]
    fn pem_append_orphan_end_tracks_open_state_and_split_markers() {
        let d = "-----";
        // Blocker 1: no open block in fed.
        let end_rsa = format!("AAAABBBB\n{d}END RSA PRIVATE KEY{d}\nafter\n");
        assert!(pem_append_has_orphan_end("QUJD\n", &end_rsa));

        // Blocker 2: earlier closed RSA block does not authorize an EC END.
        let closed_rsa =
            format!("{d}BEGIN RSA PRIVATE KEY{d}\n11112222\n{d}END RSA PRIVATE KEY{d}\nQUJDREVG\n");
        let end_ec = format!("AAAABBBB\n{d}END EC PRIVATE KEY{d}\nafter\n");
        assert!(pem_append_has_orphan_end(&closed_rsa, &end_ec));

        // Open RSA block closed legitimately by matching END is safe.
        let open_rsa = format!("{d}BEGIN RSA PRIVATE KEY{d}\nAAAABBBB\n");
        assert!(!pem_append_has_orphan_end(&open_rsa, &end_rsa));

        // Open RSA block closed, then a second orphaned EC END in rest is rejected.
        let close_then_orphan =
            format!("CCCC\n{d}END RSA PRIVATE KEY{d}\nDDDD\n{d}END EC PRIVATE KEY{d}\n");
        assert!(pem_append_has_orphan_end(&open_rsa, &close_then_orphan));

        // Split BEGIN across fed/rest boundary is safe.
        let split_begin_fed = format!("intro\n{d}BEGIN RSA ");
        let split_begin_rest = format!("PRIVATE KEY{d}\nAAAABBBB\n{d}END RSA PRIVATE KEY{d}\n");
        assert!(!pem_append_has_orphan_end(
            &split_begin_fed,
            &split_begin_rest
        ));

        // Split orphaned END across fed/rest boundary is rejected.
        let split_end_fed = format!("12345678\n{d}END RSA ");
        let split_end_rest = format!("PRIVATE KEY{d}\nafter\n");
        assert!(pem_append_has_orphan_end(&split_end_fed, &split_end_rest));

        // Incomplete END at EOF of rest while no block is open is rejected conservatively.
        let partial_end = format!("AAAABBBB\n{d}END RSA PRIV");
        assert!(pem_append_has_orphan_end("QUJDREVG\n", &partial_end));
    }

    #[test]
    fn pem_scanner_is_linear_on_repeated_markers_in_one_line() {
        let d = "-----";
        let line = format!("{d}BEGIN foo ").repeat(50_000);
        let start = std::time::Instant::now();
        assert_eq!(pem_complete_prefix_end(&line), line.len());
        assert!(!pem_append_has_orphan_end(&line, "tail"));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "PEM scan took {:?}",
            start.elapsed()
        );
    }
}
