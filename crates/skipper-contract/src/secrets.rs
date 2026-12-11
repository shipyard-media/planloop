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
    fn description_never_echoes_the_token() {
        let d = find_secret("sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ").unwrap();
        assert!(!d.contains("ABCDEF"));
    }
}
