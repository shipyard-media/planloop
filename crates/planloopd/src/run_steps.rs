//! What the agent did for each request, as one ordered list of steps (planloop#152). Kip draws
//! its working line, the steps that open from it and the dots on its waterline from this list.
//!
//! The list is read from the trace. The same fold makes a conversation's history (the whole
//! trace at once) and the live `step` events (one trace event at a time), so an app shows the
//! same steps while a run is going, after it and after a restart.
//!
//! A step is a stage of a coding job, a tool call, a note (text the agent wrote on the way,
//! such as the plan) or a thought. The text of notes and thoughts is left out of the list and
//! only says `has_text`: [`with_text`] has it, for when somebody opens the steps.

use std::collections::{HashMap, HashSet};

use planloop_contract::parse_rfc3339_nanos;
use serde_json::{json, Value};

/// The trace event that holds the text of a note or a thought.
pub const TEXT_EVENT: &str = "step.text";
/// The trace event for something a coding agent did with its own tools, which planloopd only
/// hears about (its own tools are `tool.call` and `tool.result`).
pub const TOOL_EVENT: &str = "step.tool";

/// Most text kept for one step, and for all the steps of one run, in bytes.
pub const MAX_STEP_TEXT: usize = 16 * 1024;
pub const MAX_RUN_TEXT: usize = 256 * 1024;

/// What a trace event changed.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A step that started, or that has more to say. The whole row.
    Step(Value),
    /// The run ended: `{run, state, ms, waited_ms, by?}`.
    Run(Value),
}

#[derive(Default)]
struct Run {
    rows: Vec<Value>,
    at: HashMap<String, usize>,
    /// When each open row started.
    since: HashMap<String, i128>,
    /// The stage of a coding job that is open, and its name.
    stage: Option<(String, String)>,
    started: Option<i128>,
    /// Asks the person hasn't answered yet, and since when there has been at least one.
    waiting: HashSet<String>,
    waiting_since: Option<i128>,
    waited: i128,
    text: usize,
    /// Who answered in place of the conversation's model ("Claude Code").
    by: Option<String>,
    end: Option<Value>,
}

/// Folds trace events into steps, run by run.
#[derive(Default)]
pub struct Fold {
    order: Vec<String>,
    runs: HashMap<String, Run>,
}

fn ms(from: i128, to: i128) -> u64 {
    ((to - from).max(0) / 1_000_000) as u64
}

impl Fold {
    /// Folds one trace event and says what changed, if anything did.
    pub fn push(&mut self, ev: &Value) -> Vec<Change> {
        let (Some(ty), Some(id)) = (ev["type"].as_str(), ev["run"].as_str()) else {
            return Vec::new();
        };
        let now = ev["ts"].as_str().and_then(parse_rfc3339_nanos).unwrap_or(0);
        if !self.runs.contains_key(id) {
            self.order.push(id.to_string());
        }
        let run = self.runs.entry(id.to_string()).or_default();
        let s = |k: &str| ev[k].as_str().unwrap_or("").to_string();
        match ty {
            "run.start" => {
                run.started = Some(now);
                Vec::new()
            }
            // The name goes when the chat's own model took over again.
            crate::right_model::HANDOVER_EVENT => {
                run.by = ev["name"].as_str().map(str::to_string);
                Vec::new()
            }
            "run.end" => run.finish(id, ev, now),
            "approval.requested" => run.wait(s("approval"), now),
            "question.asked" => run.wait(s("tc"), now),
            "approval.resolved" => run.answered(&s("approval"), now),
            "question.answered" => run.answered(&s("tc"), now),
            "tool.call" => {
                let tool = s("tool");
                if crate::engine::is_quiet_tool(&tool) {
                    return Vec::new();
                }
                let mut row = json!({"kind": "tool", "tool": tool, "state": "started"});
                if let Some(target) = crate::engine::tool_target(&tool, &ev["args"]) {
                    row["target"] = json!(target);
                }
                run.open(id, &s("tc"), row, ev, now)
            }
            "tool.result" => run.close(&s("tc"), ev["ok"].as_bool(), now),
            TOOL_EVENT => {
                let step = s("step");
                if ev["state"] != "started" {
                    return run.close(&step, ev["ok"].as_bool(), now);
                }
                let mut row = json!({"kind": "tool", "tool": ev["tool"], "state": "started"});
                if ev["target"].is_string() {
                    row["target"] = ev["target"].clone();
                }
                run.open(id, &step, row, ev, now)
            }
            TEXT_EVENT => {
                let text = ev["text"].as_str().unwrap_or("");
                run.text += text.len();
                let row =
                    json!({"kind": ev["kind"], "state": "finished", "has_text": !text.is_empty()});
                run.open(id, &s("step"), row, ev, now)
            }
            // What a coder on an API model says between its tool calls.
            "message" if ev["note"] == true => {
                let row = json!({"kind": "note", "state": "finished", "has_text": true});
                run.open(id, &format!("note-{}", ev["seq"]), row, ev, now)
            }
            "workflow.stage" => run.stage(id, ev, now),
            // The checks a coding job ran, as the commands they were.
            "workflow.verify" => {
                let mut out = Vec::new();
                for (i, r) in ev["results"].as_array().into_iter().flatten().enumerate() {
                    let Some(command) = r["command"].as_str() else {
                        continue;
                    };
                    let mut row = json!({"kind": "tool", "tool": "exeat.exec", "state": "finished",
                                         "ok": r["exit_code"] == 0, "ms": r["ms"]});
                    if let Some(t) =
                        crate::engine::tool_target("exeat.exec", &json!({"command": command}))
                    {
                        row["target"] = json!(t);
                    }
                    out.extend(run.open(id, &format!("check-{}-{i}", ev["seq"]), row, ev, now));
                }
                out
            }
            "workflow.review" => {
                let text = review_text(&ev["review"]);
                let row =
                    json!({"kind": "note", "state": "finished", "has_text": !text.is_empty()});
                run.open(id, &format!("review-{}", ev["seq"]), row, ev, now)
            }
            _ => Vec::new(),
        }
    }

    /// Every step, oldest first.
    pub fn steps(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|id| self.runs.get(id))
            .flat_map(|r| r.rows.iter().cloned())
            .collect()
    }

    /// How each ended run went and how long it took, oldest first.
    pub fn ended(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|id| self.runs.get(id)?.end.clone())
            .collect()
    }

    /// Whether the run is being folded (it started since planloopd did).
    pub fn has(&self, run: &str) -> bool {
        self.runs.contains_key(run)
    }

    /// Drops a run that is over.
    pub fn forget(&mut self, run: &str) {
        self.runs.remove(run);
        self.order.retain(|r| r != run);
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// How much step text the run has so far, in bytes.
    pub fn text_len(&self, run: &str) -> usize {
        self.runs.get(run).map_or(0, |r| r.text)
    }

    /// The run's work so far: how many tools it started, and the first of them with when that
    /// was. None before the first, and while the run waits for the person.
    pub fn at_work(&self, run: &str) -> Option<(usize, String, String)> {
        let run = self.runs.get(run).filter(|r| r.waiting.is_empty())?;
        let tools = || run.rows.iter().filter(|r| r["kind"] == "tool");
        let first = tools().next()?;
        let of = |k: &str| first[k].as_str().unwrap_or("").to_string();
        Some((tools().count(), of("tool"), of("ts")))
    }

    /// The stage of a coding job that is open in the run ("code").
    pub fn open_stage(&self, run: &str) -> Option<&str> {
        self.runs.get(run)?.stage.as_ref().map(|s| s.1.as_str())
    }
}

impl Run {
    /// Adds a row, inside the open stage when there is one. A step that is already there (the
    /// same call told twice) is left alone.
    fn open(&mut self, run: &str, step: &str, row: Value, ev: &Value, now: i128) -> Vec<Change> {
        if step.is_empty() || self.at.contains_key(step) {
            return Vec::new();
        }
        let mut row = row;
        row["id"] = json!(step);
        row["run"] = json!(run);
        row["n"] = json!(self.rows.len() + 1);
        row["ts"] = ev["ts"].clone();
        if let (Some((stage, _)), true) = (&self.stage, row["kind"] != "stage") {
            row["parent"] = json!(stage);
        }
        self.at.insert(step.to_string(), self.rows.len());
        if row["state"] == "started" {
            self.since.insert(step.to_string(), now);
        }
        self.rows.push(row.clone());
        vec![Change::Step(row)]
    }

    fn close(&mut self, step: &str, ok: Option<bool>, now: i128) -> Vec<Change> {
        let Some(since) = self.since.remove(step) else {
            return Vec::new();
        };
        let row = &mut self.rows[self.at[step]];
        row["state"] = json!("finished");
        row["ms"] = json!(ms(since, now));
        if let Some(ok) = ok {
            row["ok"] = json!(ok);
        }
        vec![Change::Step(row.clone())]
    }

    fn stage(&mut self, run: &str, ev: &Value, now: i128) -> Vec<Change> {
        let name = ev["stage"].as_str().unwrap_or("").to_string();
        match ev["state"].as_str() {
            Some("started") => {
                self.stage = None;
                let id = format!("stage-{}", ev["seq"]);
                let mut row = json!({"kind": "stage", "stage": name, "state": "started"});
                if ev["attempt"].is_u64() {
                    row["attempt"] = ev["attempt"].clone();
                }
                let out = self.open(run, &id, row, ev, now);
                self.stage = Some((id, name));
                out
            }
            Some("finished") => match self.stage.take() {
                Some((id, open)) if open == name => self.close(&id, ev["ok"].as_bool(), now),
                other => {
                    self.stage = other;
                    Vec::new()
                }
            },
            // A stage that was skipped is nothing the agent did.
            _ => Vec::new(),
        }
    }

    fn wait(&mut self, ask: String, now: i128) -> Vec<Change> {
        if !ask.is_empty() && self.waiting.insert(ask) {
            self.waiting_since.get_or_insert(now);
        }
        Vec::new()
    }

    fn answered(&mut self, ask: &str, now: i128) -> Vec<Change> {
        if self.waiting.remove(ask) && self.waiting.is_empty() {
            if let Some(since) = self.waiting_since.take() {
                self.waited += (now - since).max(0);
            }
        }
        Vec::new()
    }

    fn finish(&mut self, id: &str, ev: &Value, now: i128) -> Vec<Change> {
        if let Some(since) = self.waiting_since.take() {
            self.waited += (now - since).max(0);
        }
        self.waiting.clear();
        self.stage = None;
        // Whatever was still going stopped with the run.
        let mut open: Vec<usize> = self.since.keys().map(|k| self.at[k]).collect();
        open.sort_unstable();
        self.since.clear();
        let mut out = Vec::new();
        for i in open {
            self.rows[i]["state"] = json!("finished");
            out.push(Change::Step(self.rows[i].clone()));
        }
        let mut end = json!({"run": id, "state": ev["status"]});
        // Why it ended without an answer, for a device that wasn't watching (kip#218).
        if let Some(error) = ev["error"].as_str().filter(|e| !e.trim().is_empty()) {
            end["error"] = json!(error);
        }
        if let Some(by) = &self.by {
            end["by"] = json!(by);
        }
        if let Some(started) = self.started {
            end["ms"] = json!(ms(started, now));
            end["waited_ms"] = json!(ms(0, self.waited));
        }
        // Why it ended early, so the card about it is still there when a chat is opened later.
        for k in ["early_stop", "limit"] {
            if ev[k].is_object() {
                end[k] = ev[k].clone();
            }
        }
        self.end = Some(end.clone());
        out.push(Change::Run(end));
        out
    }
}

/// A review in the reviewer's words: the verdict's summary, then what it wants changed.
fn review_text(review: &Value) -> String {
    let mut out = review["summary"].as_str().unwrap_or("").trim().to_string();
    for b in review["blockers"].as_array().into_iter().flatten() {
        if let Some(issue) = b["issue"].as_str() {
            out.push_str(&format!("\n- {}", issue.trim()));
        }
    }
    out.trim().to_string()
}

/// One run's steps with the text of its notes and thoughts (`GET /v1/runs/{id}/steps`).
pub fn with_text(events: &[Value], run: &str) -> Vec<Value> {
    let mut fold = Fold::default();
    let mut texts: HashMap<String, (String, bool)> = HashMap::new();
    for ev in events.iter().filter(|e| e["run"] == run) {
        fold.push(ev);
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        match ev["type"].as_str() {
            Some(TEXT_EVENT) => {
                texts.insert(text(&ev["step"]), (text(&ev["text"]), ev["cut"] == true));
            }
            Some("message") if ev["note"] == true => {
                texts.insert(format!("note-{}", ev["seq"]), (text(&ev["content"]), false));
            }
            Some("workflow.review") => {
                let id = format!("review-{}", ev["seq"]);
                texts.insert(id, (review_text(&ev["review"]), false));
            }
            _ => {}
        }
    }
    let mut rows = fold.steps();
    for row in &mut rows {
        let Some((text, cut)) = row["id"].as_str().and_then(|id| texts.remove(id)) else {
            continue;
        };
        row["text"] = json!(text);
        if cut {
            row["cut"] = json!(true);
        }
    }
    rows
}

/// `text` within what is left of the run's allowance, and whether it was cut.
pub fn fit(text: &str, used: usize) -> (String, bool) {
    let max = MAX_STEP_TEXT.min(MAX_RUN_TEXT.saturating_sub(used));
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// What a coding agent did with its own tools, or wrote on the way, as its output tells it.
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    Started {
        id: String,
        tool: String,
        input: Value,
    },
    Ended {
        id: String,
        ok: bool,
    },
    Thought(String),
    /// A piece of text. A reply in a chat; a note in a stage of a coding job.
    Text(String),
}

/// Claude Code's own tools by the names planloopd uses for the same thing, so an app words them
/// the same way. `None` for its bookkeeping, and for planloopd's own tools, which are already
/// steps.
pub fn claude_tool(name: &str) -> Option<&'static str> {
    Some(match name {
        "Read" | "NotebookRead" => "files.read",
        "Write" => "files.write",
        "Edit" | "MultiEdit" | "NotebookEdit" => "files.edit",
        "Glob" | "Grep" | "LS" => "files.search",
        "Bash" => "exeat.exec",
        "WebFetch" => "web.fetch",
        "WebSearch" => "web.search",
        _ => return None,
    })
}

/// What one line of Claude Code's `stream-json` output says it did.
pub fn claude_activity(line: &Value) -> Vec<Activity> {
    let blocks = line["message"]["content"].as_array();
    let mut out = Vec::new();
    for b in blocks.into_iter().flatten() {
        let id = |k: &str| {
            b[k].as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 80
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
                })
                .map(str::to_string)
        };
        match (line["type"].as_str(), b["type"].as_str()) {
            (Some("assistant"), Some("tool_use")) => {
                if let (Some(id), Some(tool)) = (id("id"), b["name"].as_str().and_then(claude_tool))
                {
                    out.push(Activity::Started {
                        id,
                        tool: tool.to_string(),
                        input: b["input"].clone(),
                    });
                }
            }
            (Some("user"), Some("tool_result")) => {
                if let Some(id) = id("tool_use_id") {
                    out.push(Activity::Ended {
                        id,
                        ok: b["is_error"] != true,
                    });
                }
            }
            (Some("assistant"), Some("thinking")) => {
                if let Some(t) = b["thinking"].as_str().filter(|t| !t.trim().is_empty()) {
                    out.push(Activity::Thought(t.trim().to_string()));
                }
            }
            (Some("assistant"), Some("text")) => {
                if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    out.push(Activity::Text(t.trim().to_string()));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace events a second apart, in run_a.
    fn trace(events: Vec<Value>) -> Vec<Value> {
        events
            .into_iter()
            .enumerate()
            .map(|(i, mut e)| {
                e["seq"] = json!(i + 1);
                e["ts"] = json!(format!("2026-12-22T10:00:{i:02}Z"));
                if e["run"].is_null() {
                    e["run"] = json!("run_a");
                }
                e
            })
            .collect()
    }

    fn fold(events: &[Value]) -> Fold {
        let mut f = Fold::default();
        for e in events {
            f.push(e);
        }
        f
    }

    fn coding() -> Vec<Value> {
        trace(vec![
            json!({"type": "run.start"}),
            json!({"type": "workflow.stage", "stage": "plan", "state": "started", "attempt": 1}),
            json!({"type": "step.text", "step": "st_1", "kind": "note", "text": "## Goal"}),
            json!({"type": "workflow.stage", "stage": "plan", "state": "finished", "ok": true}),
            json!({"type": "workflow.stage", "stage": "code", "state": "started", "attempt": 1}),
            json!({"type": "step.tool", "step": "toolu_1", "tool": "files.edit", "target": "index.html", "state": "started"}),
            json!({"type": "step.tool", "step": "toolu_1", "state": "finished", "ok": true}),
            json!({"type": "workflow.stage", "stage": "code", "state": "finished", "ok": true}),
            json!({"type": "workflow.stage", "stage": "verify", "state": "started"}),
            json!({"type": "workflow.verify", "attempt": 1, "ok": true, "results": [{"command": "npm test", "exit_code": 0, "ms": 5, "tail": ""}]}),
            json!({"type": "workflow.stage", "stage": "verify", "state": "finished", "ok": true}),
            json!({"type": "workflow.stage", "stage": "review", "state": "started"}),
            json!({"type": "workflow.review", "stage": "review", "review": {"summary": "Looks good.", "blockers": [{"id": "b1", "issue": "Name it"}]}}),
            json!({"type": "workflow.stage", "stage": "review", "state": "finished", "ok": true}),
            json!({"type": "run.end", "status": "success"}),
        ])
    }

    #[test]
    fn a_coding_job_is_its_stages_with_what_happened_inside_them() {
        let f = fold(&coding());
        let rows = f.steps();
        let stages: Vec<&str> = rows.iter().filter_map(|r| r["stage"].as_str()).collect();
        assert_eq!(stages, ["plan", "code", "verify", "review"]);
        assert!(rows.iter().all(|r| r["state"] == "finished"), "{rows:?}");
        let edit = rows.iter().find(|r| r["tool"] == "files.edit").unwrap();
        let code = rows.iter().find(|r| r["stage"] == "code").unwrap();
        assert_eq!(edit["parent"], code["id"]);
        assert_eq!(edit["target"], "index.html");
        assert_eq!(edit["ok"], true);
        assert_eq!(code["ms"], 3000);
        let check = rows.iter().find(|r| r["tool"] == "exeat.exec").unwrap();
        assert_eq!(check["target"], "npm test");
        let n: Vec<u64> = rows.iter().filter_map(|r| r["n"].as_u64()).collect();
        assert_eq!(n, (1..=rows.len() as u64).collect::<Vec<_>>());
        assert_eq!(
            f.ended(),
            [json!({"run": "run_a", "state": "success", "ms": 14000, "waited_ms": 0})]
        );
        // The list never carries the text itself.
        assert!(!json!(rows).to_string().contains("Goal"));
    }

    #[test]
    fn opening_the_steps_brings_their_text() {
        let rows = with_text(&coding(), "run_a");
        let texts: Vec<&str> = rows.iter().filter_map(|r| r["text"].as_str()).collect();
        assert_eq!(texts, ["## Goal", "Looks good.\n- Name it"]);
        assert!(with_text(&coding(), "run_other").is_empty());
    }

    #[test]
    fn live_changes_add_up_to_the_same_list() {
        let events = coding();
        let mut f = Fold::default();
        let mut live: Vec<Value> = Vec::new();
        for e in &events {
            for c in f.push(e) {
                if let Change::Step(row) = c {
                    match live.iter_mut().find(|r| r["id"] == row["id"]) {
                        Some(r) => *r = row,
                        None => live.push(row),
                    }
                }
            }
        }
        assert_eq!(live, fold(&events).steps());
    }

    #[test]
    fn time_spent_waiting_for_the_person_is_counted_apart() {
        let f = fold(&trace(vec![
            json!({"type": "run.start"}),
            json!({"type": "approval.requested", "approval": "ap_1"}),
            json!({"type": "question.asked", "tc": "tc_1"}),
            json!({"type": "approval.resolved", "approval": "ap_1"}),
            json!({"type": "question.answered", "tc": "tc_1"}),
            json!({"type": "run.end", "status": "success"}),
        ]));
        assert_eq!(f.ended()[0]["ms"], 5000);
        assert_eq!(f.ended()[0]["waited_ms"], 3000);
    }

    #[test]
    fn a_run_that_failed_says_why_in_the_history() {
        let f = fold(&trace(vec![
            json!({"type": "run.start"}),
            json!({"type": "run.end", "status": "error", "error": "stopped after 25 model calls"}),
        ]));
        assert_eq!(f.ended()[0]["state"], "error");
        assert_eq!(f.ended()[0]["error"], "stopped after 25 model calls");
        let ok = fold(&trace(vec![
            json!({"type": "run.start"}),
            json!({"type": "run.end", "status": "success"}),
        ]));
        assert!(ok.ended()[0].get("error").is_none());
    }

    #[test]
    fn a_stopped_run_leaves_nothing_going() {
        let f = fold(&trace(vec![
            json!({"type": "run.start"}),
            json!({"type": "tool.call", "tc": "tc_1", "tool": "exeat.read", "args": {"path": "a/README.md"}}),
            json!({"type": "tool.call", "tc": "tc_2", "tool": "plan.update", "args": {}}),
            json!({"type": "run.end", "status": "cancelled"}),
        ]));
        let rows = f.steps();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["target"], "README.md");
        assert_eq!(rows[0]["state"], "finished");
        assert!(rows[0]["ok"].is_null());
        assert_eq!(f.ended()[0]["state"], "cancelled");
    }

    #[test]
    fn text_is_cut_at_a_character_and_at_the_runs_allowance() {
        let (t, cut) = fit(&"é".repeat(MAX_STEP_TEXT), 0);
        assert!(cut && t.len() <= MAX_STEP_TEXT && t.ends_with('é'));
        assert_eq!(fit("hello", 0), ("hello".into(), false));
        assert_eq!(fit("hello", MAX_RUN_TEXT), (String::new(), true));
    }

    #[test]
    fn claude_code_tells_what_it_did_in_plain_tools() {
        let used = claude_activity(&json!({"type": "assistant", "message": {"content": [
            {"type": "thinking", "thinking": "Check the file first.", "signature": "x"},
            {"type": "thinking", "thinking": "", "signature": "x"},
            {"type": "text", "text": "I'll read it."},
            {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "/work/index.html"}},
            {"type": "tool_use", "id": "toolu_2", "name": "TodoWrite", "input": {}},
            {"type": "tool_use", "id": "toolu_3", "name": "mcp__planloop__memory__read", "input": {}}
        ]}}));
        assert_eq!(
            used,
            [
                Activity::Thought("Check the file first.".into()),
                Activity::Text("I'll read it.".into()),
                Activity::Started {
                    id: "toolu_1".into(),
                    tool: "files.read".into(),
                    input: json!({"file_path": "/work/index.html"})
                },
            ]
        );
        let done = claude_activity(&json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": "no"}
        ]}}));
        assert_eq!(
            done,
            [Activity::Ended {
                id: "toolu_1".into(),
                ok: false
            }]
        );
    }
}
