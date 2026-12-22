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

#[test]
fn review_verdicts() {
    run("review-verdict", |t| {
        match serde_json::from_str::<Value>(t) {
            Ok(v) => validate_review_verdict(&v),
            Err(e) => vec![e.to_string()],
        }
    });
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
        ("workflow-stage-unclosed", "unclosed workflow stage"),
        (
            "workflow-stage-double-started",
            "started again while still open",
        ),
        ("workflow-unclosed-at-run-end", "unclosed workflow"),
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

#[test]
fn workflow_replay_invariants() {
    // Skipped stage does not require a started/finished pair.
    let skipped = concat!(
        r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF03","run":"run_wf03","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF03","run":"run_wf03","seq":2,"type":"workflow.stage","stage":"verify","state":"skipped"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:02Z","conv":"conv_01WF03","run":"run_wf03","seq":3,"type":"workflow.end","status":"approved","revisions":0,"verify_fixes":0}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:03Z","conv":"conv_01WF03","run":"run_wf03","seq":4,"type":"run.end","status":"success"}"#,
        "\n",
    );
    assert!(validate_trace_replay(skipped).is_empty());

    // Unclosed stage at EOF (no run.end) is a replay error.
    let unclosed_eof = concat!(
        r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF04","run":"run_wf04","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF04","run":"run_wf04","seq":2,"type":"workflow.stage","stage":"code","state":"started"}"#,
        "\n",
    );
    let errs = validate_trace_replay(unclosed_eof);
    assert!(
        errs.iter()
            .any(|v| v.message.contains("unclosed workflow stage")),
        "{errs:?}"
    );

    // workflow.stage finished without started is a replay error.
    let unmatched_finish = concat!(
        r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF05","run":"run_wf05","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF05","run":"run_wf05","seq":2,"type":"workflow.stage","stage":"plan","state":"finished","ok":true}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:02Z","conv":"conv_01WF05","run":"run_wf05","seq":3,"type":"run.end","status":"success"}"#,
        "\n",
    );
    let errs = validate_trace_replay(unmatched_finish);
    assert!(
        errs.iter()
            .any(|v| v.message.contains("without an open started")),
        "{errs:?}"
    );

    // workflow.end after run.end is a replay error.
    let after_run_end = concat!(
        r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF06","run":"run_wf06","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF06","run":"run_wf06","seq":2,"type":"run.end","status":"success"}"#,
        "\n",
        r#"{"v":1,"ts":"2026-12-18T10:00:02Z","conv":"conv_01WF06","run":"run_wf06","seq":3,"type":"workflow.end","status":"approved","revisions":0,"verify_fixes":0}"#,
        "\n",
    );
    let errs = validate_trace_replay(after_run_end);
    assert!(
        errs.iter()
            .any(|v| v.message.contains("workflow.end after run_wf06 ended")),
        "{errs:?}"
    );
}

#[test]
fn steer_message_fields_and_secret_rejection() {
    let valid_steer_msg: Value = serde_json::from_str(
        r#"{"v":1,"ts":"2026-12-21T10:00:00Z","conv":"conv_01STR0","run":"run_str0","seq":1,"type":"message","role":"user","content":"Also add tests","client_message_id":"cid-1","disposition":"steered","steered":true,"target_run":"run_str0","steer_id":"str_01ABCD"}"#,
    )
    .unwrap();
    assert!(validate_trace_event(&valid_steer_msg).is_empty());

    let valid_applied: Value = serde_json::from_str(
        r#"{"v":1,"ts":"2026-12-21T10:00:01Z","conv":"conv_01STR0","run":"run_str0","seq":2,"type":"steer.applied","target_run":"run_str0","steer_id":"str_01ABCD","at":"stage_boundary","stage":"code"}"#,
    )
    .unwrap();
    assert!(validate_trace_event(&valid_applied).is_empty());

    let secret_steer: Value = serde_json::from_str(
        r#"{"v":1,"ts":"2026-12-21T10:00:01Z","conv":"conv_01STR0","run":"run_str0","seq":2,"type":"steer.accepted","target_run":"run_str0","steer_id":"str_01ABCD","content":"use key sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ"}"#,
    )
    .unwrap();
    let errs = validate_trace_event(&secret_steer);
    assert!(!errs.is_empty());
    assert!(errs.iter().all(|e| !e.contains("ABCDEFGH")), "{errs:?}");
}
