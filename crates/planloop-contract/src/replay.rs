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
    open_stages: Vec<(String, usize)>,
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
            "workflow.stage" => {
                let stage = s("stage");
                match s("state").as_str() {
                    "started" => {
                        state.open_stages.push((stage, line));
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
                state.ended = true;
            }
            _ => {}
        }
    }
    for (run_id, state) in &runs {
        if !state.ended && !state.open_stages.is_empty() {
            for (stage, opened_line) in &state.open_stages {
                out.push(Violation {
                    line: *opened_line,
                    message: format!("unclosed workflow stage {stage} in {run_id} at end of trace"),
                });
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
