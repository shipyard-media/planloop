use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::Value;

use crate::schemas::validate_trace_event;
use crate::time::parse_rfc3339_nanos;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// 1-based line in trace.jsonl.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

#[derive(Default)]
struct RunState {
    ended: bool,
    open_tools: BTreeSet<String>,
    open_approvals: BTreeSet<String>,
    open_steers: BTreeSet<String>,
    open_stages: Vec<(String, usize)>,
    workflow_started: Option<usize>,
    workflow_ended: bool,
}

/// Replay a whole `trace.jsonl` and check the cross-line rules.
///
/// Per line: valid JSON, valid against the schema, no key-like strings.
/// Across lines (PROPOSED, see SPEC.md):
/// - one conversation per file, `seq` is 1, 2, 3, … with no gaps;
/// - timestamps never go backwards;
/// - every run starts with `run.start`, and nothing follows its `run.end` (including
///   `workflow.end`);
/// - `tc` ids are unique, each `tool.result` answers an open `tool.call`, and none is left
///   open at `run.end`;
/// - each `approval.resolved` answers an earlier `approval.requested`, once, and no
///   approval is left open at `run.end`;
/// - `workflow.stage` `started` and `finished` pairs balance before `run.end` or end of
///   trace (`skipped` does not require a pair).
pub fn validate_trace_replay(jsonl: &str) -> Vec<Violation> {
    let mut out = Vec::new();
    let mut conv: Option<String> = None;
    let mut last_seq = 0u64;
    let mut last_ts: Option<i128> = None;
    let mut runs: BTreeMap<String, RunState> = BTreeMap::new();
    let mut all_tc: BTreeSet<String> = BTreeSet::new();
    let mut open_approvals: BTreeSet<String> = BTreeSet::new();
    let mut seen_approvals: BTreeSet<String> = BTreeSet::new();
    let mut any = false;

    for (i, raw) in jsonl.lines().enumerate() {
        let line = i + 1;
        if raw.trim().is_empty() {
            continue;
        }
        any = true;
        let ev: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                out.push(Violation {
                    line,
                    message: format!("not valid JSON: {e}"),
                });
                continue;
            }
        };
        let errs = validate_trace_event(&ev);
        if !errs.is_empty() {
            out.extend(errs.into_iter().map(|message| Violation { line, message }));
            continue; // envelope can't be trusted for the cross-line checks
        }
        let mut bad = |message: String| out.push(Violation { line, message });
        let s = |k: &str| ev[k].as_str().unwrap_or_default().to_string();

        match &conv {
            None => conv = Some(s("conv")),
            Some(c) if *c != s("conv") => bad(format!(
                "conv {} differs from {c}; one conversation per trace.jsonl",
                s("conv")
            )),
            _ => {}
        }
        let seq = ev["seq"].as_u64().unwrap_or(0);
        if seq != last_seq + 1 {
            bad(format!(
                "seq {seq} follows {last_seq}; expected {}",
                last_seq + 1
            ));
        }
        last_seq = seq;
        if let Some(ts) = parse_rfc3339_nanos(&s("ts")) {
            if last_ts.is_some_and(|p| ts < p) {
                bad("ts is earlier than the previous line".into());
            }
            last_ts = Some(ts);
        }

        let run = s("run");
        let ty = s("type");
        if ty == "run.start" {
            if runs.contains_key(&run) {
                bad(format!("{run} already started"));
            }
            runs.entry(run.clone()).or_default();
            continue;
        }
        let Some(state) = runs.get_mut(&run) else {
            bad(format!("{ty} for {run} before its run.start"));
            continue;
        };
        if state.ended {
            bad(format!("{ty} after {run} ended"));
            continue;
        }
        match ty.as_str() {
            "tool.call" => {
                let tc = s("tc");
                if !all_tc.insert(tc.clone()) {
                    bad(format!("duplicate tool call id {tc}"));
                }
                state.open_tools.insert(tc);
            }
            "tool.result" => {
                let tc = s("tc");
                if !state.open_tools.remove(&tc) {
                    bad(format!(
                        "tool.result for {tc} without an open tool.call in {run}"
                    ));
                }
            }
            "approval.requested" => {
                let ap = s("approval");
                if open_approvals.contains(&ap) {
                    bad(format!("approval {ap} requested again while still open"));
                }
                seen_approvals.insert(ap.clone());
                open_approvals.insert(ap.clone());
                state.open_approvals.insert(ap);
            }
            "approval.resolved" => {
                let ap = s("approval");
                state.open_approvals.remove(&ap);
                if !open_approvals.remove(&ap) {
                    bad(format!(
                        "approval.resolved for {ap} without an open approval.requested"
                    ));
                }
            }
            "steer.accepted" => {
                let sid = s("steer_id");
                if !state.open_steers.insert(sid.clone()) {
                    bad(format!("duplicate steer_id {sid} in {run}"));
                }
            }
            "steer.applied" => {
                let sid = s("steer_id");
                if !state.open_steers.remove(&sid) {
                    bad(format!(
                        "steer.applied for {sid} without an open steer.accepted in {run}"
                    ));
                }
            }
            "steer.rejected" => {
                let sid = s("steer_id");
                if !state.open_steers.remove(&sid) {
                    bad(format!(
                        "steer.rejected for {sid} without an open steer.accepted in {run}"
                    ));
                }
            }
            "workflow.start" => {
                if state.workflow_started.is_some() && !state.workflow_ended {
                    bad(format!(
                        "workflow.start repeated while workflow is already open in {run}"
                    ));
                } else {
                    state.workflow_started = Some(line);
                    state.workflow_ended = false;
                }
            }
            "workflow.end" => {
                state.workflow_ended = true;
            }
            "workflow.stage" => {
                let stage = s("stage");
                match s("state").as_str() {
                    "started" => {
                        if state
                            .open_stages
                            .iter()
                            .any(|(open_stage, _)| open_stage == &stage)
                        {
                            bad(format!(
                                "workflow.stage {stage} started again while still open in {run}"
                            ));
                        } else {
                            state.open_stages.push((stage, line));
                        }
                    }
                    "finished" => {
                        if let Some(pos) = state
                            .open_stages
                            .iter()
                            .rposition(|(open_stage, _)| open_stage == &stage)
                        {
                            state.open_stages.remove(pos);
                        } else {
                            bad(format!(
                                "workflow.stage finished for {stage} without an open started in {run}"
                            ));
                        }
                    }
                    "skipped" => {}
                    _ => {}
                }
            }
            "run.end" => {
                if !state.open_tools.is_empty() {
                    let ids: Vec<_> = state.open_tools.iter().cloned().collect();
                    bad(format!(
                        "run.end with unanswered tool calls: {}",
                        ids.join(", ")
                    ));
                }
                if !state.open_approvals.is_empty() {
                    let ids: Vec<_> = state.open_approvals.iter().cloned().collect();
                    bad(format!(
                        "run.end with unresolved approvals: {}",
                        ids.join(", ")
                    ));
                }
                if !state.open_steers.is_empty() {
                    let ids: Vec<_> = state.open_steers.iter().cloned().collect();
                    bad(format!("run.end with unclosed steers: {}", ids.join(", ")));
                }
                if !state.open_stages.is_empty() {
                    let names: Vec<_> = state
                        .open_stages
                        .iter()
                        .map(|(st, _)| st.as_str())
                        .collect();
                    bad(format!(
                        "run.end with unclosed workflow stages: {}",
                        names.join(", ")
                    ));
                    state.open_stages.clear();
                }
                if state.workflow_started.is_some() && !state.workflow_ended {
                    bad(format!(
                        "run.end with unclosed workflow (workflow.start without workflow.end) in {run}"
                    ));
                    state.workflow_ended = true;
                }
                state.ended = true;
            }
            _ => {}
        }
    }
    for (run_id, state) in &runs {
        if !state.ended {
            if !state.open_stages.is_empty() {
                for (stage, opened_line) in &state.open_stages {
                    out.push(Violation {
                        line: *opened_line,
                        message: format!(
                            "unclosed workflow stage {stage} in {run_id} at end of trace"
                        ),
                    });
                }
            }
            if let Some(started_line) = state.workflow_started {
                if !state.workflow_ended {
                    out.push(Violation {
                        line: started_line,
                        message: format!(
                            "unclosed workflow in {run_id} at end of trace (workflow.start without workflow.end)"
                        ),
                    });
                }
            }
        }
    }
    if !any {
        out.push(Violation {
            line: 0,
            message: "empty trace".into(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_workflow_stage_started_twice_without_finished() {
        let trace = concat!(
            r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF10","run":"run_wf10","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF10","run":"run_wf10","seq":2,"type":"workflow.start","roles":{"planner":"local/coder","coder":"local/coder","reviewer":"local/coder","rereviewer":"local/coder"},"cross_family":false,"base":"abc1234","verify":[]}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:02Z","conv":"conv_01WF10","run":"run_wf10","seq":3,"type":"workflow.stage","stage":"code","state":"started"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:03Z","conv":"conv_01WF10","run":"run_wf10","seq":4,"type":"workflow.stage","stage":"code","state":"started"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:04Z","conv":"conv_01WF10","run":"run_wf10","seq":5,"type":"workflow.stage","stage":"code","state":"finished","ok":true}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:05Z","conv":"conv_01WF10","run":"run_wf10","seq":6,"type":"workflow.end","status":"approved","revisions":0,"verify_fixes":0}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:06Z","conv":"conv_01WF10","run":"run_wf10","seq":7,"type":"run.end","status":"success"}"#,
            "\n",
        );
        let errs = validate_trace_replay(trace);
        assert!(
            errs.iter()
                .any(|v| v.message.contains("started again while still open")),
            "{errs:?}"
        );
    }

    #[test]
    fn flags_workflow_start_without_workflow_end() {
        let trace_run_end = concat!(
            r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF11","run":"run_wf11","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF11","run":"run_wf11","seq":2,"type":"workflow.start","roles":{"planner":"local/coder","coder":"local/coder","reviewer":"local/coder","rereviewer":"local/coder"},"cross_family":false,"base":"abc1234","verify":[]}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:02Z","conv":"conv_01WF11","run":"run_wf11","seq":3,"type":"run.end","status":"error"}"#,
            "\n",
        );
        let errs = validate_trace_replay(trace_run_end);
        assert!(
            errs.iter().any(|v| v.message.contains("unclosed workflow")),
            "{errs:?}"
        );

        let trace_eof = concat!(
            r#"{"v":1,"ts":"2026-12-18T10:00:00Z","conv":"conv_01WF12","run":"run_wf12","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-18-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-18T10:00:01Z","conv":"conv_01WF12","run":"run_wf12","seq":2,"type":"workflow.start","roles":{"planner":"local/coder","coder":"local/coder","reviewer":"local/coder","rereviewer":"local/coder"},"cross_family":false,"base":"abc1234","verify":[]}"#,
            "\n",
        );
        let errs_eof = validate_trace_replay(trace_eof);
        assert!(
            errs_eof
                .iter()
                .any(|v| v.message.contains("unclosed workflow")),
            "{errs_eof:?}"
        );
    }

    #[test]
    fn steer_events_validate_and_reject_after_run_end_or_unmatched() {
        let valid = concat!(
            r#"{"v":1,"ts":"2026-12-21T10:00:00Z","conv":"conv_01STR1","run":"run_str1","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-21-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:01Z","conv":"conv_01STR1","run":"run_str1","seq":2,"type":"message","role":"user","content":"Build X","client_message_id":"msg-1","disposition":"started"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:02Z","conv":"conv_01STR1","run":"run_str1","seq":3,"type":"message","role":"user","content":"Actually use Postgres","client_message_id":"msg-2","disposition":"steered","steered":true,"target_run":"run_str1","steer_id":"str_01ABCD"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:03Z","conv":"conv_01STR1","run":"run_str1","seq":4,"type":"steer.accepted","target_run":"run_str1","steer_id":"str_01ABCD","client_message_id":"msg-2","content":"Actually use Postgres"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:04Z","conv":"conv_01STR1","run":"run_str1","seq":5,"type":"steer.applied","target_run":"run_str1","steer_id":"str_01ABCD","client_message_id":"msg-2","at":"before_model"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:05Z","conv":"conv_01STR1","run":"run_str1","seq":6,"type":"message","role":"user","content":"One more tweak","client_message_id":"msg-3","disposition":"steered","steered":true,"target_run":"run_str1","steer_id":"str_02EFGH"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:06Z","conv":"conv_01STR1","run":"run_str1","seq":7,"type":"steer.accepted","target_run":"run_str1","steer_id":"str_02EFGH","client_message_id":"msg-3","content":"One more tweak"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:07Z","conv":"conv_01STR1","run":"run_str1","seq":8,"type":"steer.rejected","target_run":"run_str1","steer_id":"str_02EFGH","client_message_id":"msg-3","reason":"run_ended","promoted_run":"run_str2"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:08Z","conv":"conv_01STR1","run":"run_str1","seq":9,"type":"run.end","status":"success"}"#,
            "\n",
        );
        let errs = validate_trace_replay(valid);
        assert!(errs.is_empty(), "{errs:?}");

        let after_end = concat!(
            r#"{"v":1,"ts":"2026-12-21T10:00:00Z","conv":"conv_01STR2","run":"run_str1","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-21-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:01Z","conv":"conv_01STR2","run":"run_str1","seq":2,"type":"run.end","status":"success"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:02Z","conv":"conv_01STR2","run":"run_str1","seq":3,"type":"steer.accepted","target_run":"run_str1","steer_id":"str_01ABCD","content":"late"}"#,
            "\n",
        );
        let errs = validate_trace_replay(after_end);
        assert!(
            errs.iter()
                .any(|v| v.message.contains("after run_str1 ended")),
            "{errs:?}"
        );

        let unmatched = concat!(
            r#"{"v":1,"ts":"2026-12-21T10:00:00Z","conv":"conv_01STR3","run":"run_str1","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-21-x.md"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:01Z","conv":"conv_01STR3","run":"run_str1","seq":2,"type":"steer.applied","target_run":"run_str1","steer_id":"str_01ABCD","at":"before_model"}"#,
            "\n",
            r#"{"v":1,"ts":"2026-12-21T10:00:02Z","conv":"conv_01STR3","run":"run_str1","seq":3,"type":"run.end","status":"success"}"#,
            "\n",
        );
        let errs = validate_trace_replay(unmatched);
        assert!(
            errs.iter()
                .any(|v| v.message.contains("without an open steer.accepted")),
            "{errs:?}"
        );
    }
}
