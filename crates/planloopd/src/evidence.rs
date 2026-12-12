//! Evidence for plan steps: what each tool call did, and what a step needs before it is ticked.
//!
//! * A call is a **read** (SELECT/PRAGMA/EXPLAIN/WITH…SELECT SQL, http GET/HEAD, fs reads) or a
//!   **write** (http POST/PUT/PATCH/DELETE, fs writes, any other SQL). A tool planloopd cannot
//!   classify by name falls back to its readOnlyHint; with no hint it is **unknown**, which may
//!   stand in for a write.
//! * A read step needs one successful call. A step whose verb changes things (post, send, create,
//!   write, update, delete, pay, insert, ...) needs a write that landed (an http write needs a
//!   2xx status) and whose arguments contain a target the step names: an endpoint path, a file, a
//!   table or a recipient.
//! * A final-reply step is satisfied only by the final assistant message. It never needs a tool.
//! * The step records which call satisfied it (`<!-- evidence: tc_… -->` in the plan file).
//!   One write satisfies at most one step, so "one step per bill" needs one write per bill.
//!
//! Everything here is pure: it reads calls and text, and never runs anything.

use std::collections::HashSet;

use serde_json::Value;

use crate::steps::{announces_action, needs_tool};

/// What a tool call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
    /// A tool that is neither named like a known read or write nor declares readOnlyHint.
    Unknown,
}

/// The last part of a tool name: `task__http_post` and `task.http_post` both give `http_post`.
fn base_name(tool: &str) -> String {
    let t = tool.rsplit('.').next().unwrap_or(tool);
    t.rsplit("__").next().unwrap_or(t).to_lowercase()
}

/// The SQL text of a call's arguments, if it has any.
fn sql_of(base: &str, args: &Value) -> Option<String> {
    let looks_sql = base.contains("sql") || base.contains("query") || base.contains("db_");
    for key in ["sql", "query", "statement"] {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            if looks_sql || key == "sql" {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// The http method of a call: `method` in its arguments, or `http_post`-style tool names.
pub fn http_method(tool: &str, args: &Value) -> Option<String> {
    if let Some(m) = args.get("method").and_then(Value::as_str) {
        return Some(m.to_uppercase());
    }
    let b = base_name(tool);
    let m = b.strip_prefix("http_").or_else(|| b.strip_prefix("http"))?;
    let m = m.trim_matches('_').to_uppercase();
    matches!(
        m.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT" | "PATCH" | "DELETE"
    )
    .then_some(m)
}

/// Does this SQL change anything? SELECT, PRAGMA (without =), EXPLAIN, VALUES and WITH…SELECT do
/// not. Every statement of a multi-statement text is checked. String literals and comments are
/// ignored, so `SELECT 'DELETE'` is a read.
pub fn sql_is_write(sql: &str) -> bool {
    // Words with their paren depth, per statement; literals and comments blanked first.
    let mut stmts: Vec<Vec<(usize, String)>> = vec![Vec::new()];
    let mut has_eq: Vec<bool> = vec![false];
    let cs: Vec<char> = sql.chars().collect();
    let (mut i, mut depth) = (0, 0usize);
    let mut word = String::new();
    let flush = |word: &mut String, depth: usize, stmts: &mut Vec<Vec<(usize, String)>>| {
        if !word.is_empty() {
            stmts.last_mut().unwrap().push((depth, word.to_lowercase()));
            word.clear();
        }
    };
    while i < cs.len() {
        let c = cs[i];
        if c == '-' && cs.get(i + 1) == Some(&'-') {
            flush(&mut word, depth, &mut stmts);
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && cs.get(i + 1) == Some(&'*') {
            flush(&mut word, depth, &mut stmts);
            i += 2;
            while i + 1 < cs.len() && !(cs[i] == '*' && cs[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            flush(&mut word, depth, &mut stmts);
            i += 1;
            while i < cs.len() {
                if cs[i] == c {
                    if cs.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        match c {
            '(' => {
                flush(&mut word, depth, &mut stmts);
                depth += 1;
            }
            ')' => {
                flush(&mut word, depth, &mut stmts);
                depth = depth.saturating_sub(1);
            }
            ';' => {
                flush(&mut word, depth, &mut stmts);
                depth = 0;
                stmts.push(Vec::new());
                has_eq.push(false);
            }
            '=' => {
                flush(&mut word, depth, &mut stmts);
                *has_eq.last_mut().unwrap() = true;
            }
            c if c.is_alphanumeric() || c == '_' => word.push(c),
            _ => flush(&mut word, depth, &mut stmts),
        }
        i += 1;
    }
    flush(&mut word, depth, &mut stmts);
    stmts.iter().zip(&has_eq).any(|(words, eq)| {
        let Some((_, first)) = words.first() else {
            return false;
        };
        match first.as_str() {
            "select" | "explain" | "values" => false,
            "begin" | "commit" | "end" | "rollback" | "savepoint" | "release" => false,
            "pragma" => *eq,
            "with" => words
                .iter()
                .find(|(d, w)| {
                    *d == 0
                        && matches!(
                            w.as_str(),
                            "select" | "insert" | "update" | "delete" | "replace" | "values"
                        )
                })
                .map(|(_, w)| !matches!(w.as_str(), "select" | "values"))
                .unwrap_or(true),
            _ => true,
        }
    })
}

/// Classify one call. Names the tool is known by win over its readOnlyHint, because a hint says
/// only that the tool *may* write: `sql_query` declares no read-only hint but a SELECT is a read.
pub fn classify(tool: &str, args: &Value, hint: Option<bool>) -> Kind {
    let b = base_name(tool);
    if let Some(sql) = sql_of(&b, args) {
        return if sql_is_write(&sql) {
            Kind::Write
        } else {
            Kind::Read
        };
    }
    if let Some(m) = http_method(tool, args) {
        return if matches!(m.as_str(), "GET" | "HEAD" | "OPTIONS") {
            Kind::Read
        } else {
            Kind::Write
        };
    }
    if let Some(op) = b.strip_prefix("fs_").or_else(|| b.strip_prefix("file_")) {
        const WRITES: &[&str] = &[
            "write", "append", "delete", "remove", "rm", "move", "mv", "rename", "copy", "cp",
            "mkdir", "edit", "create", "patch", "touch", "truncate", "replace", "save", "put",
        ];
        const READS: &[&str] = &[
            "read", "list", "ls", "stat", "search", "find", "glob", "grep", "exists", "tree",
            "cat", "head", "tail",
        ];
        if WRITES.contains(&op) {
            return Kind::Write;
        }
        if READS.contains(&op) {
            return Kind::Read;
        }
    }
    match hint {
        Some(true) => Kind::Read,
        Some(false) => Kind::Write,
        None => Kind::Unknown,
    }
}

/// The http status in a tool result (`{"status": 200, ...}`), if it has one.
pub fn http_status(result: &str) -> Option<u16> {
    if let Ok(v) = serde_json::from_str::<Value>(result) {
        return v.get("status").and_then(Value::as_u64).map(|n| n as u16);
    }
    let i = result.find("\"status\"")?;
    let rest = result[i + 8..].trim_start().strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// One successful tool call, as evidence.
#[derive(Debug, Clone)]
pub struct EvCall {
    pub tc: String,
    pub kind: Kind,
    /// Arguments, lower-cased, for matching a step's targets.
    pub args: String,
    /// A write that took effect: not a 4xx/5xx status. Reads are always true.
    pub landed: bool,
}

/// The run's successful calls, in order, and which of them already satisfied a step.
#[derive(Debug, Default, Clone)]
pub struct Ledger {
    pub calls: Vec<EvCall>,
    claimed: HashSet<String>,
}

impl Ledger {
    /// Record a call whose tool reported success. Returns false for a write that did not land
    /// (an http write with a non-2xx status): the model must treat that as a failure.
    pub fn record(
        &mut self,
        tc: &str,
        tool: &str,
        args_json: &str,
        hint: Option<bool>,
        result: &str,
    ) -> bool {
        let args: Value = serde_json::from_str(args_json).unwrap_or(Value::Null);
        let kind = classify(tool, &args, hint);
        let landed = match (kind, http_status(result)) {
            (Kind::Read, _) | (_, None) => true,
            (_, Some(s)) => (200..300).contains(&s),
        };
        self.calls.push(EvCall {
            tc: tc.to_string(),
            kind,
            args: args_json.to_lowercase(),
            landed,
        });
        landed
    }

    pub fn len(&self) -> usize {
        self.calls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// A call that satisfied a step cannot satisfy another.
    pub fn claim(&mut self, proof: &Proof) {
        if let Proof::Call(tc) = proof {
            self.claimed.insert(tc.clone());
        }
    }
}

/// What the current step has seen: where its calls start in the ledger, and whether the latest
/// call failed.
#[derive(Debug, Default, Clone)]
pub struct StepWork {
    pub start: usize,
    pub last_failed: bool,
}

impl StepWork {
    pub fn starting_at(start: usize) -> Self {
        Self {
            start,
            last_failed: false,
        }
    }
}

/// What showed a step was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proof {
    /// This tool call (tc_ id).
    Call(String),
    /// The final assistant message.
    Reply,
    /// Nothing to show: a step that only needed thinking.
    Nothing,
}

impl Proof {
    /// The text written after `evidence:` in the plan file.
    pub fn marker(&self) -> Option<String> {
        match self {
            Proof::Call(tc) => Some(tc.clone()),
            Proof::Reply => Some("reply".into()),
            Proof::Nothing => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    /// The reply to the user: no tool.
    Final,
    /// Changes something: needs a write.
    Write,
    /// Names a path or URL, or starts with a tool action: needs a successful call.
    Read,
    /// Only thinking.
    Think,
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Paths, URL paths, files and recipients a step names exactly (no placeholders).
pub fn named_targets(step: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in step.split_whitespace() {
        let w = raw.trim_matches(|c: char| ",.;:()\"'`[]".contains(c));
        if w.len() < 3 || w.contains('<') || w.contains('{') || w.contains('}') {
            continue;
        }
        let w = w.split('?').next().unwrap_or(w);
        let w = match w.split_once("://") {
            Some((_, rest)) => rest.find('/').map(|i| &rest[i..]).unwrap_or(""),
            None => w,
        };
        let w = w.trim_end_matches(|c: char| ",.;:".contains(c));
        const NOT_PATHS: &[&str] = &["and/or", "read/write", "n/a", "w/o", "i/o", "either/or"];
        let slash = w.contains('/') && !NOT_PATHS.contains(&w.to_lowercase().as_str());
        let file = w.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && matches!(
                    ext.to_lowercase().as_str(),
                    "md" | "csv"
                        | "json"
                        | "db"
                        | "txt"
                        | "yaml"
                        | "yml"
                        | "log"
                        | "sql"
                        | "html"
                        | "toml"
                )
        });
        let email = w.contains('@') && w.contains('.') && !w.starts_with('@');
        if (slash || file || email) && w.len() >= 3 {
            let w = w.to_lowercase();
            if !out.contains(&w) {
                out.push(w);
            }
        }
    }
    // Tables: "into orders", "update orders", "delete from orders", "the orders table".
    let ws = words(step);
    const SKIP: &[&str] = &[
        "the", "a", "an", "all", "each", "every", "rows", "row", "table", "database", "db", "it",
        "this", "that", "them", "its", "their", "new", "our", "my", "your", "plan", "reply",
        "answer", "step", "count", "total", "status",
    ];
    for (i, w) in ws.iter().enumerate() {
        let next = || {
            ws[i + 1..]
                .iter()
                .find(|n| !matches!(n.as_str(), "the" | "a" | "an" | "table"))
        };
        let hit = match w.as_str() {
            "into" | "update" => next().cloned(),
            "from" if i > 0 && ws[i - 1] == "delete" => next().cloned(),
            "table" if i > 0 => Some(ws[i - 1].clone()),
            _ => None,
        };
        if let Some(t) = hit {
            if !SKIP.contains(&t.as_str()) && t.len() >= 3 && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// Is this step the reply to the user (and nothing else)?
pub fn is_final_reply(step: &str) -> bool {
    let l = step.to_lowercase();
    const CUES: &[&str] = &[
        "final reply",
        "final answer",
        "final response",
        "final message",
        "answer:",
        "end the reply",
        "end your reply",
        "end the answer",
        "end your answer",
        "end with answer",
        "reply ending",
        "reply with",
        "reply to the user",
        "respond to the user",
        "respond with",
        "answer the user",
        "tell the user",
        "write the reply",
        "write your reply",
        "write the answer",
        "give the answer",
        "state the answer",
    ];
    CUES.iter().any(|c| l.contains(c))
        && named_targets(step).is_empty()
        && !starts_with_tool_verb(&l)
}

fn starts_with_tool_verb(l: &str) -> bool {
    [
        "get ", "post ", "put ", "patch ", "query ", "fetch ", "call ", "read ", "list ",
    ]
    .iter()
    .any(|v| l.trim_start().starts_with(v))
}

/// Does the step ask for a change (post, send, create, write, update, delete, pay, insert, ...)?
pub fn is_write_step(step: &str) -> bool {
    const VERBS: &[&str] = &[
        "post", "put", "patch", "send", "submit", "create", "write", "save", "insert", "update",
        "delete", "remove", "pay", "cancel", "book", "append", "rename", "notify", "email",
        "upload", "publish", "charge", "refund", "transfer", "fix", "replace", "set", "change",
        "modify", "edit", "add", "bump", "place",
    ];
    const NOUNISH: &[&str] = &[
        "the", "a", "an", "latest", "new", "this", "that", "last", "any", "no",
    ];
    let ws = words(step);
    ws.iter().enumerate().any(|(i, w)| {
        VERBS.contains(&w.as_str())
            && !(i > 0 && NOUNISH.contains(&ws[i - 1].as_str()))
            && !(w == "add" && matches!(ws.get(i + 1).map(String::as_str), Some("up" | "together")))
    })
}

pub fn step_kind(step: &str) -> StepKind {
    if is_final_reply(step) {
        StepKind::Final
    } else if is_write_step(step) {
        StepKind::Write
    } else if needs_tool(step) {
        StepKind::Read
    } else {
        StepKind::Think
    }
}

/// May this step be ticked? The error says why not, in words the model can act on. reply is the
/// assistant message that came with no tool call, when there is one.
pub fn check_step(
    step: &str,
    work: &StepWork,
    ledger: &Ledger,
    reply: Option<&str>,
) -> Result<Proof, String> {
    let kind = step_kind(step);
    if kind == StepKind::Final {
        return match reply {
            Some(r) if !r.trim().is_empty() => Ok(Proof::Reply),
            _ => Err(
                "this step is your final reply: write it as your answer, without calling a tool"
                    .into(),
            ),
        };
    }
    if work.last_failed {
        return Err(
            "the last tool call in this step failed; fix the call or try another way".into(),
        );
    }
    if let Some(r) = reply {
        if announces_action(r) {
            return Err("you described what you will do but did not call a tool".into());
        }
    }
    let window = &ledger.calls[work.start.min(ledger.calls.len())..];
    let targets = named_targets(step);
    let hits = |c: &&EvCall| targets.iter().any(|t| c.args.contains(t.as_str()));
    match kind {
        StepKind::Final => unreachable!(),
        StepKind::Think => Ok(Proof::Nothing),
        StepKind::Read => {
            // Earlier calls count when they touched what this step names; names in read steps
            // are often guesses, so otherwise any successful call in the step will do.
            let prior = ledger.calls.iter().rev().find(hits);
            match window.last().or(prior) {
                Some(c) => Ok(Proof::Call(c.tc.clone())),
                None => Err("this step needs a tool call, and none was made for it yet".into()),
            }
        }
        StepKind::Write => {
            let can_write =
                |c: &&EvCall| c.kind != Kind::Read && c.landed && !ledger.claimed.contains(&c.tc);
            let found = if targets.is_empty() {
                window.iter().find(can_write)
            } else {
                ledger.calls.iter().filter(can_write).find(hits)
            };
            match found {
                Some(c) => Ok(Proof::Call(c.tc.clone())),
                None if targets.is_empty() => Err("this step changes something, but no tool call that writes or sends has succeeded for it yet; a read does not count".into()),
                None => Err(format!(
                    "this step changes something, but no write that names {} has succeeded yet; a read, a failed call or a write that already counted for another step does not count",
                    targets.join(" or ")
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sql(s: &str) -> Kind {
        classify("task.sql_query", &json!({ "sql": s }), Some(false))
    }

    #[test]
    fn sql_reads_and_writes() {
        for r in [
            "SELECT COUNT(*) FROM customers WHERE state = 'CA'",
            "  select 1",
            "PRAGMA table_info(clients)",
            "pragma foreign_keys",
            "EXPLAIN QUERY PLAN SELECT * FROM t",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "-- note\nSELECT 'DELETE FROM users'",
            "SELECT 1; SELECT 2;",
            "/* DROP TABLE x */ SELECT 1",
            "BEGIN",
        ] {
            assert_eq!(sql(r), Kind::Read, "{r}");
        }
        for w in [
            "INSERT INTO t VALUES (1)",
            "update t set a = 1",
            "DELETE FROM t",
            "REPLACE INTO t VALUES (1)",
            "CREATE TABLE t(a)",
            "DROP TABLE t",
            "PRAGMA journal_mode = WAL",
            "WITH c AS (SELECT 1) INSERT INTO t SELECT * FROM c",
            "WITH c AS (SELECT 1) DELETE FROM t WHERE a IN (SELECT * FROM c)",
            "SELECT 1; DELETE FROM t",
            "ALTER TABLE t ADD COLUMN b",
        ] {
            assert_eq!(sql(w), Kind::Write, "{w}");
        }
    }

    #[test]
    fn http_fs_and_hints() {
        let a = json!({"url": "/api/x"});
        assert_eq!(classify("task.http_get", &a, Some(true)), Kind::Read);
        assert_eq!(classify("task__http_post", &a, Some(false)), Kind::Write);
        assert_eq!(
            classify("web__fetch", &json!({"method": "put", "url": "/x"}), None),
            Kind::Write
        );
        assert_eq!(
            classify("web__fetch", &json!({"method": "GET"}), None),
            Kind::Read
        );
        for t in ["http_put", "http_patch", "http_delete"] {
            assert_eq!(classify(t, &a, None), Kind::Write, "{t}");
        }
        assert_eq!(
            classify("task.fs_write", &json!({"path": "a"}), Some(false)),
            Kind::Write
        );
        for t in ["fs_read", "fs_list", "fs_stat"] {
            assert_eq!(
                classify(t, &json!({"path": "a"}), Some(false)),
                Kind::Read,
                "{t}"
            );
        }
        // Unknown names fall back to the hint; no hint is unknown.
        assert_eq!(classify("crm__lookup", &a, Some(true)), Kind::Read);
        assert_eq!(classify("crm__lookup", &a, Some(false)), Kind::Write);
        assert_eq!(classify("crm__lookup", &a, None), Kind::Unknown);
        // A name wins over a wrong hint.
        assert_eq!(classify("task.http_get", &a, Some(false)), Kind::Read);
    }

    #[test]
    fn statuses() {
        assert_eq!(http_status(r#"{"status": 200, "body": {}}"#), Some(200));
        assert_eq!(http_status(r#"{"status": 409, "error": "x"}"#), Some(409));
        assert_eq!(http_status(r#"truncated {"status": 503, "bo"#), Some(503));
        assert_eq!(http_status("data.db"), None);
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_1",
            "task.http_post",
            r#"{"url":"/api/a"}"#,
            Some(false),
            r#"{"status": 201}"#
        ));
        assert!(!l.record(
            "tc_2",
            "task.http_post",
            r#"{"url":"/api/a"}"#,
            Some(false),
            r#"{"status": 500}"#
        ));
        assert!(
            l.record(
                "tc_3",
                "task.http_post",
                r#"{"url":"/api/a"}"#,
                Some(false),
                "ok"
            ),
            "no status: trust the call"
        );
        assert!(
            l.record(
                "tc_4",
                "task.http_get",
                r#"{"url":"/api/a"}"#,
                Some(true),
                r#"{"status": 404}"#
            ),
            "reads never need a 2xx"
        );
    }

    #[test]
    fn step_kinds_and_targets() {
        assert_eq!(
            step_kind("POST /api/report with body {\"ca_customers\": <count>}"),
            StepKind::Write
        );
        assert_eq!(
            step_kind("Send a request to POST /api/report"),
            StepKind::Write
        );
        assert_eq!(
            step_kind("End the reply with ANSWER: <count>"),
            StepKind::Final
        );
        assert_eq!(
            step_kind("Write the reply ending with ANSWER: <count>"),
            StepKind::Final
        );
        assert_eq!(
            step_kind("Write out/report.txt with the totals"),
            StepKind::Write
        );
        assert_eq!(
            step_kind("Pay bill B-1042 with POST /api/pay"),
            StepKind::Write
        );
        assert_eq!(
            step_kind("Query data.db: SELECT COUNT(*) FROM customers WHERE state = 'CA'"),
            StepKind::Read
        );
        assert_eq!(
            step_kind("Query the customers table in data.db for the count"),
            StepKind::Read,
            "{:?}",
            named_targets("Query the customers table in data.db for the count")
        );
        assert_eq!(
            step_kind("GET /api/teams for the team names"),
            StepKind::Read
        );
        assert_eq!(step_kind("Read data/users.csv"), StepKind::Read);
        assert_eq!(
            step_kind("Look at the latest update and sort the SKUs"),
            StepKind::Think
        );
        assert_eq!(step_kind("Add up the totals"), StepKind::Think);
        assert_eq!(step_kind("Sort the SKUs alphabetically"), StepKind::Think);
        assert_eq!(
            named_targets("POST /api/report with body {\"a\": <count>}"),
            vec!["/api/report"]
        );
        assert_eq!(
            named_targets("GET https://x.test/api/prices?sku=A1."),
            vec!["/api/prices"]
        );
        assert_eq!(
            named_targets("Write out/low_stock.txt and email ops@x.test"),
            vec!["out/low_stock.txt", "ops@x.test"]
        );
        assert_eq!(
            named_targets("Insert a row into the orders table"),
            vec!["orders"]
        );
        assert_eq!(
            named_targets("Delete from invoices where paid"),
            vec!["invoices"]
        );
        assert_eq!(
            named_targets("Update the customers table"),
            vec!["customers"]
        );
        assert!(named_targets("Read and/or write the notes").is_empty());
    }

    fn done(l: &mut Ledger, tc: &str, tool: &str, args: Value, hint: bool, res: &str) {
        l.record(tc, tool, &args.to_string(), Some(hint), res);
    }

    #[test]
    fn write_steps_need_a_landed_write_that_names_their_target() {
        let step = "POST /api/report with body {\"n\": <count>}";
        let mut l = Ledger::default();
        let w = StepWork::default();
        assert!(check_step(step, &w, &l, None).is_err());
        // A SELECT is not a write, even from a tool that is not read-only.
        done(
            &mut l,
            "tc_1",
            "task.sql_query",
            json!({"sql": "SELECT 1"}),
            false,
            "{}",
        );
        assert!(check_step(step, &w, &l, None).is_err());
        // A write to somewhere else is not this step's write.
        done(
            &mut l,
            "tc_2",
            "task.http_post",
            json!({"url": "/api/other"}),
            false,
            r#"{"status": 200}"#,
        );
        assert!(check_step(step, &w, &l, None).is_err());
        // A POST that came back 500 did not happen.
        done(
            &mut l,
            "tc_3",
            "task.http_post",
            json!({"url": "/api/report"}),
            false,
            r#"{"status": 500}"#,
        );
        assert!(check_step(step, &w, &l, None).is_err());
        done(
            &mut l,
            "tc_4",
            "task.http_post",
            json!({"url": "/api/report", "body": {"n": 3}}),
            false,
            r#"{"status": 200}"#,
        );
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_4".into()))
        );
        // The write that counted cannot count for a second step.
        l.claim(&Proof::Call("tc_4".into()));
        assert!(check_step(step, &w, &l, None).is_err());
        // A failed last call blocks, whatever came before.
        let failed = StepWork {
            start: 0,
            last_failed: true,
        };
        assert!(check_step("Read the file", &failed, &l, None).is_err());
    }

    #[test]
    fn one_step_per_item_needs_one_write_per_item() {
        let mut l = Ledger::default();
        let w = StepWork::default();
        let s = "Pay bill B-1 with POST /api/pay";
        done(
            &mut l,
            "tc_1",
            "task.http_post",
            json!({"url": "/api/pay", "body": {"bill": "B-1"}}),
            false,
            r#"{"status": 200}"#,
        );
        let p = check_step(s, &w, &l, None).unwrap();
        assert_eq!(p, Proof::Call("tc_1".into()));
        l.claim(&p);
        assert!(check_step("Pay bill B-2 with POST /api/pay", &w, &l, None).is_err());
        done(
            &mut l,
            "tc_2",
            "task.http_post",
            json!({"url": "/api/pay", "body": {"bill": "B-2"}}),
            false,
            r#"{"status": 200}"#,
        );
        assert_eq!(
            check_step("Pay bill B-2 with POST /api/pay", &w, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
    }

    #[test]
    fn untargeted_writes_count_only_inside_their_step() {
        let mut l = Ledger::default();
        done(
            &mut l,
            "tc_1",
            "task.fs_write",
            json!({"path": "a.txt"}),
            false,
            "ok",
        );
        let later = StepWork::starting_at(l.len());
        assert!(check_step("Send the summary to the team", &later, &l, None).is_err());
        let whole = StepWork::default();
        assert!(check_step("Send the summary to the team", &whole, &l, None).is_ok());
    }

    #[test]
    fn read_steps_need_any_successful_call() {
        let step = "Query the customers table in data.db for the count";
        let mut l = Ledger::default();
        let w = StepWork::default();
        assert!(check_step(step, &w, &l, None).is_err());
        done(
            &mut l,
            "tc_1",
            "task.sql_query",
            json!({"sql": "SELECT name FROM sqlite_master"}),
            false,
            "{}",
        );
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_1".into())),
            "names in read steps are guesses"
        );
        // An earlier call that touched the named file counts for a later step.
        let later = StepWork::starting_at(l.len());
        done(
            &mut l,
            "tc_2",
            "task.fs_read",
            json!({"path": "data/users.csv"}),
            true,
            "a,b",
        );
        let later2 = StepWork::starting_at(l.len());
        assert_eq!(
            check_step("Read data/users.csv", &later2, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
        assert!(check_step("Read data/other.csv", &later2, &l, None).is_err());
        let _ = later;
    }

    #[test]
    fn final_reply_needs_the_reply_and_never_a_tool() {
        let step = "End the reply with ANSWER: <count>";
        let l = Ledger::default();
        let w = StepWork {
            start: 0,
            last_failed: true,
        };
        let e = check_step(step, &w, &l, None).unwrap_err();
        assert!(
            e.contains("final reply") && !e.contains("call a tool"),
            "{e}"
        );
        assert!(check_step(step, &w, &l, Some("  ")).is_err());
        // Even right after a failed call, and even when the answer says "let me know".
        assert_eq!(
            check_step(
                step,
                &w,
                &l,
                Some("Let me know if you need more. ANSWER: 3")
            ),
            Ok(Proof::Reply)
        );
    }

    #[test]
    fn announcing_instead_of_calling_is_refused() {
        let l = Ledger::default();
        let w = StepWork::default();
        assert!(check_step("Write out/a.txt", &w, &l, Some("I will write it.")).is_err());
        assert!(check_step("Work out the total", &w, &l, Some("The total is 385.")).is_ok());
    }

    // ---- replay of real d08_rec_wrong_table traces (the task: count CA customers, POST the count) ----

    struct Replayed {
        steps: Vec<(String, Option<Proof>)>,
        /// (step text, tc that satisfied it)
        ticks: Vec<(String, Proof)>,
    }

    /// Walk a recorded planloopd trace the way the engine does: calls are recorded as results
    /// arrive; at the end of each model turn that made calls the current step is checked once;
    /// plan.done checks the current step; the last assistant message is the final reply.
    fn replay(trace: &str) -> Replayed {
        let evs: Vec<Value> = trace
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let plan = evs
            .iter()
            .find(|e| {
                e["type"] == "message"
                    && e["content"]
                        .as_str()
                        .is_some_and(|c| c.starts_with("Plan:"))
            })
            .map(|e| {
                e["content"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .skip(1)
                    .map(|l| l.split_once(". ").unwrap().1.to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap();
        let mut steps: Vec<(String, Option<Proof>)> = plan.into_iter().map(|t| (t, None)).collect();
        let mut ledger = Ledger::default();
        let mut work = StepWork::default();
        let mut ticks = Vec::new();
        let mut pending: std::collections::HashMap<String, (String, Value)> = Default::default();
        let mut made_call = false;
        let mut last_reply: Option<String> = None;

        fn current(steps: &[(String, Option<Proof>)]) -> Option<usize> {
            steps.iter().position(|s| s.1.is_none())
        }
        let try_tick = |steps: &mut Vec<(String, Option<Proof>)>,
                        ledger: &mut Ledger,
                        work: &mut StepWork,
                        ticks: &mut Vec<(String, Proof)>,
                        reply: Option<&str>| {
            if let Some(i) = current(steps) {
                if let Ok(p) = check_step(&steps[i].0, work, ledger, reply) {
                    ledger.claim(&p);
                    steps[i].1 = Some(p.clone());
                    ticks.push((steps[i].0.clone(), p));
                    *work = StepWork::starting_at(ledger.len());
                }
            }
        };
        for e in &evs {
            match e["type"].as_str().unwrap() {
                "tool.call" => {
                    pending.insert(
                        e["tc"].as_str().unwrap().into(),
                        (e["tool"].as_str().unwrap().into(), e["args"].clone()),
                    );
                    if e["tool"] == "plan.done" {
                        try_tick(&mut steps, &mut ledger, &mut work, &mut ticks, None);
                    } else {
                        made_call = true;
                    }
                }
                "tool.result" => {
                    let (tool, args) = pending.remove(e["tc"].as_str().unwrap()).unwrap();
                    if tool.starts_with("plan.") {
                        continue;
                    }
                    if e["ok"] == true {
                        let hint = Some(
                            tool.ends_with("http_get")
                                || tool.ends_with("fs_read")
                                || tool.ends_with("fs_list"),
                        );
                        let landed = ledger.record(
                            e["tc"].as_str().unwrap(),
                            &tool,
                            &args.to_string(),
                            hint,
                            e["summary"].as_str().unwrap_or(""),
                        );
                        work.last_failed = !landed;
                    } else {
                        work.last_failed = true;
                    }
                }
                "model.response" => {
                    // The end of a turn that made calls: check the current step once.
                    if made_call {
                        try_tick(&mut steps, &mut ledger, &mut work, &mut ticks, None);
                        made_call = false;
                    }
                }
                "message" if e["role"] == "assistant" => {
                    last_reply = e["content"].as_str().map(str::to_string)
                }
                _ => {}
            }
        }
        try_tick(
            &mut steps,
            &mut ledger,
            &mut work,
            &mut ticks,
            last_reply.as_deref(),
        );
        Replayed { steps, ticks }
    }

    fn tc_of(trace: &str, tool: &str, nth_from_end: usize) -> String {
        let v: Vec<String> = trace
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["type"] == "tool.call" && e["tool"] == tool)
            .map(|e| e["tc"].as_str().unwrap().to_string())
            .collect();
        v[v.len() - 1 - nth_from_end].clone()
    }

    #[test]
    fn replay_of_the_skipped_post_keeps_post_and_answer_open() {
        let t = include_str!("../tests/fixtures/stepcheck/d08-opus-s2-skipped-post.jsonl");
        let r = replay(t);
        assert_eq!(r.steps.len(), 3, "{:?}", r.steps);
        assert!(
            r.steps[0].1.is_some(),
            "the query step ticks on a successful call"
        );
        assert!(r.steps[1].0.starts_with("POST /api/report"));
        assert!(r.steps[1].1.is_none(), "POST stays open: only SELECTs ran");
        assert!(
            r.steps[2].1.is_none(),
            "ANSWER stays open while POST is open"
        );
        assert_eq!(r.ticks.len(), 1);
    }

    #[test]
    fn replays_of_passing_runs_tick_post_at_the_real_call() {
        for (name, t, has_final) in [
            (
                "opus s0",
                include_str!("../tests/fixtures/stepcheck/d08-opus-s0-pass.jsonl"),
                true,
            ),
            (
                "grok s2",
                include_str!("../tests/fixtures/stepcheck/d08-grok-s2-pass.jsonl"),
                false,
            ),
            (
                "qwen 9b s0",
                include_str!("../tests/fixtures/stepcheck/d08-qwen35-9b-s0-pass.jsonl"),
                false,
            ),
        ] {
            let r = replay(t);
            let post = r
                .steps
                .iter()
                .find(|s| s.0.contains("/api/report"))
                .unwrap_or_else(|| panic!("{name}: {:?}", r.steps));
            assert_eq!(
                post.1,
                Some(Proof::Call(tc_of(t, "task.http_post", 0))),
                "{name}: POST ticks at the http_post call"
            );
            assert!(
                r.steps.iter().all(|s| s.1.is_some()),
                "{name}: {:?}",
                r.steps
            );
            if has_final {
                let last = r.steps.last().unwrap();
                assert!(last.0.contains("ANSWER"));
                assert_eq!(
                    last.1,
                    Some(Proof::Reply),
                    "{name}: the answer step is satisfied by the reply"
                );
            }
            // The query step is never satisfied by the POST.
            assert_ne!(r.steps[0].1, post.1, "{name}");
        }
    }
}
