use std::sync::OnceLock;

use jsonschema::{Registry, Validator};
use serde_json::Value;

use crate::frontmatter::{parse_front_matter, parse_plan_steps};
use crate::secrets::scan_value_for_secrets;

const COMMON: &str = include_str!("../schemas/common.schema.json");
const TRACE_EVENT: &str = include_str!("../schemas/trace-event.schema.json");
const PLAN: &str = include_str!("../schemas/plan.schema.json");
const SESSION_SUMMARY: &str = include_str!("../schemas/session-summary.schema.json");
const CONFIG: &str = include_str!("../schemas/config.schema.json");
const REVIEW_VERDICT: &str = include_str!("../schemas/review-verdict.schema.json");

/// Which Markdown front matter schema to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontMatterKind {
    Plan,
    SessionSummary,
}

struct Validators {
    trace_event: Validator,
    plan: Validator,
    session_summary: Validator,
    config: Validator,
    review_verdict: Validator,
}

fn load(src: &str) -> Value {
    serde_json::from_str(src).expect("embedded schema is valid JSON")
}

fn validators() -> &'static Validators {
    static V: OnceLock<Validators> = OnceLock::new();
    V.get_or_init(|| {
        let mut reg = Registry::new();
        for (uri, src) in [
            ("urn:planloop:schema:1:common", COMMON),
            ("urn:planloop:schema:1:trace-event", TRACE_EVENT),
            ("urn:planloop:schema:1:plan", PLAN),
            ("urn:planloop:schema:1:session-summary", SESSION_SUMMARY),
            ("urn:planloop:schema:1:config", CONFIG),
            ("urn:planloop:schema:1:review-verdict", REVIEW_VERDICT),
        ] {
            reg = reg.add(uri, load(src)).expect("schema registers");
        }
        let reg = reg.prepare().expect("registry prepares");
        let build = |src: &str| {
            jsonschema::options()
                .with_registry(&reg)
                .build(&load(src))
                .expect("embedded schema compiles")
        };
        Validators {
            trace_event: build(TRACE_EVENT),
            plan: build(PLAN),
            session_summary: build(SESSION_SUMMARY),
            config: build(CONFIG),
            review_verdict: build(REVIEW_VERDICT),
        }
    })
}

fn errors(v: &Validator, instance: &Value) -> Vec<String> {
    v.iter_errors(instance)
        .map(|e| {
            let msg = e.to_string();
            // Schema errors quote the offending value; never let a key into logs or output.
            if crate::secrets::find_secret(&msg).is_some() {
                format!(
                    "value rejected: looks like a real key (at {})",
                    e.instance_path()
                )
            } else {
                format!("{msg} (at {})", e.instance_path())
            }
        })
        .collect()
}

/// Validate one trace event object against `trace-event.schema.json`, then scan it for
/// anything that looks like a real key. Empty result means valid.
pub fn validate_trace_event(event: &Value) -> Vec<String> {
    let mut out = errors(&validators().trace_event, event);
    if let Some(hit) = scan_value_for_secrets(event) {
        out.push(format!("looks like a real key: {hit}"));
    }
    out
}

/// Validate a Markdown file's front matter. For plans this also checks that step ids are unique.
pub fn validate_front_matter(kind: FrontMatterKind, markdown: &str) -> Vec<String> {
    let (fm, body) = match parse_front_matter(markdown) {
        Ok(x) => x,
        Err(e) => return vec![e.to_string()],
    };
    let v = validators();
    let mut out = match kind {
        FrontMatterKind::Plan => errors(&v.plan, &fm),
        FrontMatterKind::SessionSummary => errors(&v.session_summary, &fm),
    };
    if kind == FrontMatterKind::Plan {
        let mut seen = std::collections::BTreeSet::new();
        for step in parse_plan_steps(body) {
            if let Some(id) = step.id {
                if !seen.insert(id.clone()) {
                    out.push(format!("duplicate step id `{id}` (line {})", step.line));
                }
            }
        }
    }
    if let Some(hit) = scan_value_for_secrets(&fm) {
        out.push(format!(
            "front matter looks like it holds a real key: {hit}"
        ));
    }
    out
}

/// Validate `config.yaml` text. Key values are never allowed in it.
pub fn validate_config_yaml(yaml: &str) -> Vec<String> {
    let value: Value = match serde_yaml_ng::from_str(yaml) {
        Ok(v) => v,
        Err(e) => return vec![format!("not valid YAML: {e}")],
    };
    let mut out = errors(&validators().config, &value);
    if let Some(hit) = scan_value_for_secrets(&value) {
        out.push(format!("config looks like it holds a real key: {hit}"));
    }
    out
}

/// Validate a coding workflow review verdict JSON object against `review-verdict.schema.json`,
/// then scan it for anything that looks like a real key. Empty result means valid.
pub fn validate_review_verdict(verdict: &Value) -> Vec<String> {
    let mut out = errors(&validators().review_verdict, verdict);
    if let Some(hit) = scan_value_for_secrets(verdict) {
        out.push(format!("review verdict looks like a real key: {hit}"));
    }
    out
}
