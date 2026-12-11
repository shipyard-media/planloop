//! A cheap tripwire, not a vault: refuse to write things that look like real keys.
//! Skipper never holds real keys (exeat does), so any hit in a trace, plan or config is a bug.
//! Logbook needs the same check for memory writes, so this is a shared piece.

use serde_json::Value;

const PREFIXES: &[(&str, usize)] = &[
    ("sk-ant-", 20),
    ("sk-proj-", 20),
    ("sk-", 32),
    ("ghp_", 30),
    ("gho_", 30),
    ("github_pat_", 30),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("AIza", 30),
    ("AKIA", 16),
];

/// Returns a short description of the first suspicious token in `s`, never the token itself.
pub fn find_secret(s: &str) -> Option<String> {
    if s.contains("-----BEGIN") && s.contains("PRIVATE KEY-----") {
        return Some("a private key block".into());
    }
    let is_tok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for tok in s.split(|c: char| !is_tok(c)) {
        for (prefix, min) in PREFIXES {
            if tok.starts_with(prefix) && tok.len() >= *min {
                return Some(format!("a `{prefix}…` token ({} chars)", tok.len()));
            }
        }
    }
    if let Some(i) = s.find("Bearer ") {
        let t: String = s[i + 7..]
            .chars()
            .take_while(|c| is_tok(*c) || *c == '.')
            .collect();
        if t.len() >= 20 && !t.starts_with("exeat-placeholder-") {
            return Some(format!("a bearer token ({} chars)", t.len()));
        }
    }
    None
}

/// Replace every key-like token in `s` with `[redacted]`. Used before anything a person or a
/// model typed is written to a trace or sent to a model.
pub fn redact_secrets(s: &str) -> String {
    if find_secret(s).is_none() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    // Private key blocks: drop the whole block.
    while let (Some(a), Some(b)) = (rest.find("-----BEGIN"), rest.find("PRIVATE KEY-----")) {
        if b < a {
            break;
        }
        let end = rest[b + 16..]
            .find("PRIVATE KEY-----")
            .map(|e| b + 16 + e + 16)
            .unwrap_or(b + 16);
        out.push_str(&rest[..a]);
        out.push_str("[redacted]");
        rest = &rest[end..];
    }
    out.push_str(rest);
    let is_tok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.';
    let mut result = String::with_capacity(out.len());
    let mut tok = String::new();
    let mut prev_bearer = false;
    let flush = |tok: &mut String, result: &mut String, prev_bearer: &mut bool| {
        if !tok.is_empty() {
            let bearer_hit = *prev_bearer && tok.len() >= 20 && !tok.starts_with("exeat-placeholder-");
            if bearer_hit || find_secret(tok).is_some() {
                result.push_str("[redacted]");
            } else {
                result.push_str(tok);
            }
            *prev_bearer = tok == "Bearer";
            tok.clear();
        }
    };
    for c in out.chars() {
        if is_tok(c) {
            tok.push(c);
        } else {
            flush(&mut tok, &mut result, &mut prev_bearer);
            if c != ' ' {
                prev_bearer = false;
            }
            result.push(c);
        }
    }
    flush(&mut tok, &mut result, &mut prev_bearer);
    result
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
    use super::*;

    #[test]
    fn flags_keys_not_placeholders() {
        assert!(find_secret("x-api-key: sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ").is_some());
        assert!(find_secret("Bearer abcdefghijklmnopqrstuvwxyz0123").is_some());
        assert!(find_secret("Bearer exeat-placeholder-anthropic-0001").is_none());
        assert!(find_secret("exeat-placeholder-anthropic-0001").is_none());
        assert!(find_secret("the task-list skill is fine; sk-short").is_none());
    }

    #[test]
    fn redacts_in_place() {
        let r = redact_secrets("key sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ and Bearer abcdefghijklmnopqrstuvwxyz0123 ok");
        assert_eq!(r, "key [redacted] and Bearer [redacted] ok");
        assert!(find_secret(&r).is_none());
        assert_eq!(redact_secrets("nothing here"), "nothing here");
    }

    #[test]
    fn description_never_echoes_the_token() {
        let d = find_secret("sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ").unwrap();
        assert!(!d.contains("ABCDEF"));
    }
}
