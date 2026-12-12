use std::fmt;

use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub enum FrontMatterError {
    Missing,
    Unterminated,
    BadYaml(String),
    NotAMapping,
}

impl fmt::Display for FrontMatterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "no front matter: file must start with a `---` line"),
            Self::Unterminated => write!(f, "front matter is not closed with a `---` line"),
            Self::BadYaml(e) => write!(f, "front matter is not valid YAML: {e}"),
            Self::NotAMapping => write!(f, "front matter must be a YAML mapping"),
        }
    }
}

impl std::error::Error for FrontMatterError {}

/// Readers look for the closing line within this many lines (agreed with Musterbook).
pub const MAX_FRONT_MATTER_LINES: usize = 1000;

/// Split `---\n<yaml>\n---\n<body>` into the YAML (as JSON) and the body.
/// Readers accept `---` or `...` as the closing line; writers emit `---` only.
pub fn parse_front_matter(markdown: &str) -> Result<(Value, &str), FrontMatterError> {
    let text = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or(FrontMatterError::Missing)?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n').take(MAX_FRONT_MATTER_LINES) {
        let t = line.trim_end();
        if t == "---" || t == "..." {
            let yaml = &rest[..offset];
            let body = &rest[offset + line.len()..];
            let value: Value = if yaml.trim().is_empty() {
                Value::Object(Default::default())
            } else {
                serde_yaml_ng::from_str(yaml)
                    .map_err(|e| FrontMatterError::BadYaml(e.to_string()))?
            };
            if !value.is_object() {
                return Err(FrontMatterError::NotAMapping);
            }
            return Ok((value, body));
        }
        offset += line.len();
    }
    Err(FrontMatterError::Unterminated)
}

/// Like `parse_front_matter`, but a file with no front matter at all is fine: it yields an
/// empty mapping and the whole text as the body (hand-written notes). Malformed front matter
/// is still an error.
pub fn parse_front_matter_lenient(markdown: &str) -> Result<(Value, &str), FrontMatterError> {
    match parse_front_matter(markdown) {
        Err(FrontMatterError::Missing) => Ok((Value::Object(Default::default()), markdown)),
        other => other,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanStep {
    /// 1-based line within the body.
    pub line: usize,
    pub done: bool,
    /// From `<!-- step:ID -->`. Humans may add steps without one.
    pub id: Option<String>,
    pub text: String,
    /// From a second comment on the same line, `<!-- evidence: tc_… -->`: which tool call (or
    /// `reply`) showed the step was done. Older readers ignore it.
    pub evidence: Option<String>,
}

/// Find task-list items (`- [ ]` / `- [x]`) and their optional `<!-- step:ID -->` markers.
pub fn parse_plan_steps(body: &str) -> Vec<PlanStep> {
    let mut out = Vec::new();
    for (i, raw) in body.lines().enumerate() {
        let t = raw.trim_start();
        let rest = match t.strip_prefix("- [").or_else(|| t.strip_prefix("* [")) {
            Some(r) => r,
            None => continue,
        };
        let mut chars = rest.chars();
        let mark = chars.next();
        if chars.next() != Some(']') {
            continue;
        }
        let done = match mark {
            Some(' ') => false,
            Some('x') | Some('X') => true,
            _ => continue,
        };
        let after = chars.as_str();
        let (text, id, evidence) = match after.find("<!--") {
            Some(start) => {
                let comment = &after[start + 4..];
                let end = comment.find("-->");
                let id = end.and_then(|end| {
                    comment[..end]
                        .trim()
                        .strip_prefix("step:")
                        .map(|s| s.trim().to_string())
                });
                // Any later comment on the line may carry `evidence: <tc_id|reply>`.
                let evidence = end.and_then(|end| {
                    comment[end + 3..].split("<!--").skip(1).find_map(|c| {
                        let c = c.split("-->").next().unwrap_or("").trim();
                        c.strip_prefix("evidence:")
                            .map(|e| e.trim().to_string())
                            .filter(|e| !e.is_empty())
                    })
                });
                (after[..start].trim().to_string(), id, evidence)
            }
            None => (after.trim().to_string(), None, None),
        };
        out.push(PlanStep {
            line: i + 1,
            done,
            id,
            text,
            evidence,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_front_matter() {
        let (fm, body) = parse_front_matter("---\nschema: 1\n---\nhello\n").unwrap();
        assert_eq!(fm["schema"], 1);
        assert_eq!(body, "hello\n");
    }

    #[test]
    fn errors() {
        assert_eq!(
            parse_front_matter("# x").unwrap_err(),
            FrontMatterError::Missing
        );
        assert_eq!(
            parse_front_matter("---\na: 1\n").unwrap_err(),
            FrontMatterError::Unterminated
        );
        assert_eq!(
            parse_front_matter("---\n- a\n---\n").unwrap_err(),
            FrontMatterError::NotAMapping
        );
    }

    #[test]
    fn dots_terminator_and_lenient() {
        let (fm, body) = parse_front_matter("---\nschema: 1\n...\nhello\n").unwrap();
        assert_eq!(fm["schema"], 1);
        assert_eq!(body, "hello\n");
        let (fm, body) = parse_front_matter_lenient("# just a note\n").unwrap();
        assert!(fm.as_object().unwrap().is_empty());
        assert_eq!(body, "# just a note\n");
        assert_eq!(
            parse_front_matter_lenient("---\na: 1\n").unwrap_err(),
            FrontMatterError::Unterminated
        );
        let long = format!("---\n{}---\n", "a: 1\n".repeat(MAX_FRONT_MATTER_LINES));
        assert_eq!(
            parse_front_matter(&long).unwrap_err(),
            FrontMatterError::Unterminated
        );
    }

    #[test]
    fn steps() {
        let s = parse_plan_steps("- [x] one <!-- step:s1 -->\n  - [ ] two\n- not a step\n");
        assert_eq!(s.len(), 2);
        assert!(s[0].done && s[0].id.as_deref() == Some("s1") && s[0].text == "one");
        assert!(!s[1].done && s[1].id.is_none() && s[1].line == 2);
        assert!(s[0].evidence.is_none() && s[1].evidence.is_none());
    }

    #[test]
    fn evidence_is_a_second_comment_that_older_readers_skip() {
        let body = "- [x] POST /api/report <!-- step:s2 --> <!-- evidence: tc_01ABC -->\n- [x] Reply <!-- step:s3 --> <!-- evidence:reply -->\n- [x] bare <!-- step:s4 --> <!-- note -->\n";
        let s = parse_plan_steps(body);
        assert_eq!(s[0].id.as_deref(), Some("s2"));
        assert_eq!(s[0].text, "POST /api/report");
        assert_eq!(s[0].evidence.as_deref(), Some("tc_01ABC"));
        assert_eq!(s[1].evidence.as_deref(), Some("reply"));
        assert_eq!(s[2].id.as_deref(), Some("s4"));
        assert_eq!(s[2].evidence, None);
    }
}
