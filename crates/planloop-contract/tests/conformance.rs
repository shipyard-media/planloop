//! Contract conformance: every fixture under `contract/fixtures/` must behave as its folder says.
//!
//! contract/fixtures/<kind>/valid/*    must validate with no violations
//! contract/fixtures/<kind>/invalid/*  must produce at least one violation
//!
//! Other projects (Logbook, exeat) can copy the fixtures and run the same loop in their CI.

use std::fs;
use std::path::{Path, PathBuf};

use planloop_contract::*;
use serde_json::Value;

fn fixtures(kind: &str, state: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contract/fixtures")
        .join(kind)
        .join(state);
    let mut files: Vec<_> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no fixtures in {}", dir.display());
    files
}

fn run(kind: &str, check: impl Fn(&str) -> Vec<String>) {
    let mut failures = Vec::new();
    for state in ["valid", "invalid"] {
        for path in fixtures(kind, state) {
            let text = fs::read_to_string(&path).unwrap();
            let errs = check(&text);
            let name = format!(
                "{kind}/{state}/{}",
                path.file_name().unwrap().to_string_lossy()
            );
            match (state, errs.is_empty()) {
                ("valid", false) => failures.push(format!("{name} should be valid but: {errs:?}")),
                ("invalid", true) => failures.push(format!("{name} should be rejected but passed")),
                _ => {}
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn trace_events() {
    run("trace-event", |t| match serde_json::from_str::<Value>(t) {
        Ok(v) => validate_trace_event(&v),
        Err(e) => vec![e.to_string()],
    });
}

#[test]
fn trace_replays() {
    run("trace-replay", |t| {
        validate_trace_replay(t)
            .iter()
            .map(|v| v.to_string())
            .collect()
    });
}

#[test]
fn plan_front_matter() {
    run("plan", |t| validate_front_matter(FrontMatterKind::Plan, t));
}

#[test]
fn session_summary_front_matter() {
    run("session-summary", |t| {
        validate_front_matter(FrontMatterKind::SessionSummary, t)
    });
}

#[test]
fn config() {
    run("config", validate_config_yaml);
}

/// Pin the specific reason for the invalid replays that matter most, so a fixture can't
/// start failing for the wrong reason (for example a typo) and still look green.
#[test]
fn invalid_replays_fail_for_the_intended_reason() {
    let expect = [
        ("seq-gap", "expected"),
        ("tool-result-without-call", "without an open tool.call"),
        ("duplicate-tc", "duplicate tool call id"),
        (
            "approval-resolved-without-request",
            "without an open approval.requested",
        ),
        ("event-after-run-end", "after run_8fa2 ended"),
        ("missing-run-start", "before its run.start"),
        ("timestamps-go-backwards", "earlier than the previous line"),
        ("secret-in-args", "looks like a real key"),
        ("secret-in-message", "looks like a real key"),
        ("mixed-conversations", "one conversation per trace.jsonl"),
        ("unresolved-tool-call-at-run-end", "unanswered tool calls"),
        ("not-json", "not valid JSON"),
        ("approval-open-at-run-end", "unresolved approvals"),
    ];
    for (name, needle) in expect {
        let p = fixtures("trace-replay", "invalid")
            .into_iter()
            .find(|p| p.file_stem().unwrap() == name)
            .unwrap_or_else(|| panic!("fixture {name} missing"));
        let errs: Vec<String> = validate_trace_replay(&fs::read_to_string(p).unwrap())
            .iter()
            .map(|v| v.to_string())
            .collect();
        assert!(
            errs.iter().any(|e| e.contains(needle)),
            "{name}: wanted `{needle}`, got {errs:?}"
        );
    }
    let dup = fs::read_to_string(
        fixtures("plan", "invalid")
            .into_iter()
            .find(|p| p.file_stem().unwrap() == "duplicate-step-ids")
            .unwrap(),
    )
    .unwrap();
    assert!(validate_front_matter(FrontMatterKind::Plan, &dup)
        .iter()
        .any(|e| e.contains("duplicate step id")));
}

#[test]
fn api_key_never_survives_in_error_output() {
    let v: Value = serde_json::from_str(
        r#"{"v":1,"ts":"2026-12-11T09:44:00-08:00","conv":"conv_01JF8Q","run":"run_8fa2","seq":1,"type":"message","role":"user","content":"sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ"}"#,
    )
    .unwrap();
    let errs = validate_trace_event(&v);
    assert!(!errs.is_empty());
    assert!(errs.iter().all(|e| !e.contains("ABCDEFGH")), "{errs:?}");
}

#[test]
fn config_errors_never_echo_a_key() {
    let errs = validate_config_yaml(
        &fs::read_to_string(
            fixtures("config", "invalid")
                .into_iter()
                .find(|p| p.file_stem().unwrap() == "secret-id-is-a-key-value")
                .unwrap(),
        )
        .unwrap(),
    );
    assert!(!errs.is_empty());
    assert!(errs.iter().all(|e| !e.contains("AAAAAAAA")), "{errs:?}");
}
