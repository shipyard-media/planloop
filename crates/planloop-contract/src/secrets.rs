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

/// Label of a PEM private-key marker line, e.g. RSA PRIVATE KEY or OPENSSH PRIVATE KEY.
fn pem_label(line: &str, kind: &str) -> Option<String> {
    let marker = format!("-----{kind} ");
    let start = line.find(marker.as_str())? + marker.len();
    let rest = &line[start..];
    // The marker itself ends at its closing dashes; text may follow it on the same line.
    let close = rest.find("-----")?;
    let label = rest[..close].trim();
    (!label.is_empty() && label.contains("PRIVATE KEY"))
        .then(|| label.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Replace every PEM private-key block with the redaction marker. A block runs from its
/// BEGIN line through the END line with the same label (an END line for a different key type
/// inside the block does not end it), or to the end of the text when no matching END line
/// follows. The line rules below only match the BEGIN line, which would leave the key body.
fn redact_private_key_blocks(s: &str) -> String {
    if !s.contains("PRIVATE KEY") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut pos = 0;
    while pos < s.len() {
        let Some(rel) = s[pos..].find("-----BEGIN ") else {
            break;
        };
        let b = pos + rel;
        let line_end = s[b..].find('\n').map_or(s.len(), |n| b + n);
        let Some(label) = pem_label(&s[b..line_end], "BEGIN") else {
            pos = b + "-----BEGIN ".len();
            continue;
        };
        out.push_str(&s[copied..b]);
        out.push_str("[redacted]");
        let mut scan = line_end;
        let mut end_of_block = s.len();
        while scan < s.len() {
            let Some(er) = s[scan..].find("-----END ") else {
                break;
            };
            let e = scan + er;
            let e_line_end = s[e..].find('\n').map_or(s.len(), |n| e + n);
            if pem_label(&s[e..e_line_end], "END").as_deref() == Some(label.as_str()) {
                end_of_block = e_line_end;
                break;
            }
            scan = e + "-----END ".len();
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
}
