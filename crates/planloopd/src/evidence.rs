//! Evidence for plan steps: what each tool call did, and what a step needs before it is ticked.
//!
//! * A call is a read (SELECT/PRAGMA/EXPLAIN/WITH..SELECT SQL, http GET/HEAD, fs reads, or any
//!   tool that declares readOnlyHint) or a write (http POST/PUT/PATCH/DELETE, fs writes, other
//!   SQL). A tool that is neither named like a known read or write nor declares a hint is
//!   unknown; an unknown call counts only for a step whose named target it matches exactly.
//! * A read step needs one successful call. A step whose verb changes things (post, send, create,
//!   write, update, delete, pay, insert, archive, deploy, ...) needs a write that landed and
//!   whose parsed target field (http url path, fs path, SQL table, recipient) equals a target
//!   the step names. A substring somewhere in the arguments never counts, and /api/reports is
//!   not /api/report. An http write lands only with a numeric top-level 2xx status.
//! * A final-reply step is satisfied only by the final assistant message. It never needs a
//!   tool. A step that both writes and replies ("Email the summary and reply with the id")
//!   needs the write and then the reply.
//! * A ticked step records which call satisfied it (an evidence comment in the plan file). One
//!   write satisfies at most one step.
//!
//! Classification only feeds evidence. A write misread as a read (EXPLAIN ANALYZE DELETE,
//! SELECT ... INTO, a PRAGMA setter written with parentheses) leaves its step open, which fails
//! closed; that is deliberate, so keep it that way. Everything here is pure: it reads calls and
//! text and never runs anything.

use std::collections::HashSet;

use serde_json::Value;

use crate::steps::{announces_action, needs_tool, redirect_hint};

mod main_rules;

/// What a tool call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
    /// Not named like a known read or write and no readOnlyHint.
    Unknown,
}

/// Which sort of tool made the call, which decides what its target can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Http,
    Fs,
    Sql,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Class {
    pub kind: Kind,
    pub via: Via,
}

const HTTP_VERBS: &[&str] = &["GET", "HEAD", "OPTIONS", "POST", "PUT", "PATCH", "DELETE"];
const HTTP_SERVERS: &[&str] = &["http", "https", "api", "web", "rest"];

/// (server, tool): "task.http_post" and "task__http_post" give ("task", "http_post").
fn split_name(tool: &str) -> (String, String) {
    let t = tool.to_lowercase().replace("__", ".");
    let mut parts = t.rsplit('.');
    let base = parts.next().unwrap_or("").to_string();
    let server = parts.next().unwrap_or("").to_string();
    (server, base)
}

fn has_url_key(args: &Value) -> bool {
    ["url", "uri", "endpoint", "href"]
        .iter()
        .any(|k| args.get(*k).is_some_and(Value::is_string))
}

/// The http method of a call: from the tool name (http_post, api.get) or from a method argument
/// that is an http verb on a call that names a url. A method that is anything else
/// ("get_user" on an rpc tool) is not http.
pub fn http_method(tool: &str, args: &Value) -> Option<String> {
    http_method_from(tool, args).map(|(m, _)| m)
}

/// The http method of a call and whether the tool's own name gave it (true) or only a model-chosen
/// argument did (false).
fn http_method_from(tool: &str, args: &Value) -> Option<(String, bool)> {
    let (server, b) = split_name(tool);
    if let Some(m) = b.strip_prefix("http") {
        let m = m.trim_matches('_').to_uppercase();
        if HTTP_VERBS.contains(&m.as_str()) {
            return Some((m, true));
        }
    }
    let up = b.to_uppercase();
    if HTTP_VERBS.contains(&up.as_str()) && HTTP_SERVERS.contains(&server.as_str()) {
        return Some((up, true));
    }
    let m = args.get("method").and_then(Value::as_str)?.to_uppercase();
    let httpish = has_url_key(args) || matches!(b.as_str(), "fetch" | "request" | "http" | "curl");
    (HTTP_VERBS.contains(&m.as_str()) && httpish).then_some((m, false))
}

/// A tool that talks http, by name. Redirect hints are taken only from these.
pub fn is_http_tool(tool: &str) -> bool {
    http_method(tool, &Value::Null).is_some()
}

struct Word {
    depth: usize,
    text: String,
    quoted: bool,
}

/// SQL split into statements of words with their paren depth. Comments and string literals are
/// dropped; quoted identifiers keep their text and are marked, so they are never keywords.
fn sql_statements(sql: &str) -> Vec<(Vec<Word>, bool)> {
    fn flush(word: &mut String, depth: usize, stmts: &mut [(Vec<Word>, bool)]) {
        if !word.is_empty() {
            stmts.last_mut().unwrap().0.push(Word {
                depth,
                text: word.to_lowercase(),
                quoted: false,
            });
            word.clear();
        }
    }
    let cs: Vec<char> = sql.chars().collect();
    let mut stmts: Vec<(Vec<Word>, bool)> = vec![(Vec::new(), false)];
    let (mut i, mut depth) = (0usize, 0usize);
    let mut word = String::new();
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
        if c == '\'' {
            flush(&mut word, depth, &mut stmts);
            i += 1;
            while i < cs.len() {
                if cs[i] == '\'' {
                    if cs.get(i + 1) == Some(&'\'') {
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
        if c == '"' || c == '\x60' || c == '[' {
            flush(&mut word, depth, &mut stmts);
            let close = if c == '[' { ']' } else { c };
            i += 1;
            let mut id = String::new();
            while i < cs.len() {
                if cs[i] == close {
                    if close != ']' && cs.get(i + 1) == Some(&close) {
                        id.push(close);
                        i += 2;
                        continue;
                    }
                    break;
                }
                id.push(cs[i]);
                i += 1;
            }
            i += 1;
            stmts.last_mut().unwrap().0.push(Word {
                depth,
                text: id.to_lowercase(),
                quoted: true,
            });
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
                stmts.push((Vec::new(), false));
            }
            '=' => {
                flush(&mut word, depth, &mut stmts);
                stmts.last_mut().unwrap().1 = true;
            }
            c if c.is_alphanumeric() || c == '_' || (c == '.' && !word.is_empty()) => word.push(c),
            _ => flush(&mut word, depth, &mut stmts),
        }
        i += 1;
    }
    flush(&mut word, depth, &mut stmts);
    stmts
}

fn kw(w: &Word) -> &str {
    if w.quoted {
        ""
    } else {
        w.text.as_str()
    }
}

const SQL_STARTS: &[&str] = &[
    "select", "insert", "update", "delete", "replace", "with", "create", "drop", "alter", "pragma",
    "explain", "values", "truncate", "begin", "commit", "rollback", "vacuum", "attach", "detach",
    "reindex", "analyze",
];

/// Does this text start like SQL? Plain English ("how do I POST to /api/report") does not.
pub fn looks_like_sql(text: &str) -> bool {
    sql_statements(text)
        .first()
        .and_then(|(w, _)| w.first())
        .is_some_and(|w| SQL_STARTS.contains(&kw(w)))
}

/// Does this SQL change anything? SELECT, PRAGMA (without =), EXPLAIN, VALUES and WITH..SELECT do
/// not. Every statement of a multi-statement text is checked. String literals and comments are
/// ignored, so SELECT 'DELETE' is a read.
pub fn sql_is_write(sql: &str) -> bool {
    sql_statements(sql).iter().any(|(words, eq)| {
        let Some(first) = words.first() else {
            return false;
        };
        match kw(first) {
            "select" | "explain" | "values" => false,
            "begin" | "commit" | "end" | "rollback" | "savepoint" | "release" => false,
            "pragma" => *eq,
            "with" => words
                .iter()
                .find(|w| {
                    w.depth == 0
                        && matches!(
                            kw(w),
                            "select" | "insert" | "update" | "delete" | "replace" | "values"
                        )
                })
                .map(|w| !matches!(kw(w), "select" | "values"))
                .unwrap_or(true),
            _ => true,
        }
    })
}

/// Tables a SQL text writes to: INSERT/REPLACE INTO t, UPDATE t, DELETE FROM t and CREATE, DROP,
/// ALTER or TRUNCATE TABLE t.
pub fn sql_write_tables(sql: &str) -> Vec<String> {
    fn table_at(words: &[Word], i: usize) -> Option<String> {
        let mut j = i;
        while words.get(j).is_some_and(|w| {
            !w.quoted
                && matches!(
                    w.text.as_str(),
                    "if" | "not"
                        | "exists"
                        | "or"
                        | "temp"
                        | "temporary"
                        | "rollback"
                        | "abort"
                        | "replace"
                        | "fail"
                        | "ignore"
                )
        }) {
            j += 1;
        }
        let mut w = words.get(j)?;
        if w.text.ends_with('.') {
            w = words.get(j + 1)?;
        }
        let t = w.text.rsplit('.').next().unwrap_or("").trim().to_string();
        (!t.is_empty()).then_some(t)
    }
    let mut out: Vec<String> = Vec::new();
    for (words, _) in sql_statements(sql) {
        for (i, w) in words.iter().enumerate() {
            if w.depth != 0 || w.quoted {
                continue;
            }
            let hit = match w.text.as_str() {
                "into" => table_at(&words, i + 1),
                "update" => table_at(&words, i + 1),
                "table" => table_at(&words, i + 1),
                "from"
                    if words[..i]
                        .iter()
                        .any(|p| !p.quoted && p.depth == 0 && p.text == "delete") =>
                {
                    table_at(&words, i + 1)
                }
                _ => None,
            };
            if let Some(t) = hit {
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// The SQL of a call, when it is one: a sql argument that starts like SQL, or a query or
/// statement argument of a tool whose name says it is a SQL tool.
fn sql_text(base: &str, args: &Value) -> Option<String> {
    for key in ["sql", "query", "statement"] {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            if (key == "sql" || base.contains("sql")) && looks_like_sql(s) {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Classify one call. Tool names that say what they do win (a http_get is a read whatever it
/// declares). Next a tool that declares readOnlyHint is a read, whatever its arguments say: a
/// kb query in plain English is not SQL, and a `method` argument can only downgrade a call to a
/// read, never turn a read-only tool into an http write. Only then is SQL parsed (sql_query
/// declares no read-only hint, but a SELECT is a read).
pub fn classify(tool: &str, args: &Value, hint: Option<bool>) -> Class {
    let (server, b) = split_name(tool);
    if let Some((m, from_name)) = http_method_from(tool, args) {
        let kind = if matches!(m.as_str(), "GET" | "HEAD" | "OPTIONS")
            || (!from_name && hint == Some(true))
        {
            Kind::Read
        } else {
            Kind::Write
        };
        return Class {
            kind,
            via: Via::Http,
        };
    }
    let fs_named = b.starts_with("fs_") || b.starts_with("file_");
    if fs_named || matches!(server.as_str(), "fs" | "file" | "files" | "filesystem") {
        let op = b
            .strip_prefix("fs_")
            .or_else(|| b.strip_prefix("file_"))
            .unwrap_or(&b);
        const WRITES: &[&str] = &[
            "write", "append", "delete", "remove", "rm", "move", "mv", "rename", "copy", "cp",
            "mkdir", "edit", "create", "patch", "touch", "truncate", "replace", "save", "put",
        ];
        const READS: &[&str] = &[
            "read", "list", "ls", "stat", "search", "find", "glob", "grep", "exists", "tree",
            "cat", "head", "tail",
        ];
        if WRITES.contains(&op) {
            return Class {
                kind: Kind::Write,
                via: Via::Fs,
            };
        }
        if READS.contains(&op) {
            return Class {
                kind: Kind::Read,
                via: Via::Fs,
            };
        }
    }
    if hint == Some(true) {
        return Class {
            kind: Kind::Read,
            via: Via::Other,
        };
    }
    if let Some(sql) = sql_text(&b, args) {
        let kind = if sql_is_write(&sql) {
            Kind::Write
        } else {
            Kind::Read
        };
        return Class {
            kind,
            via: Via::Sql,
        };
    }
    let kind = match hint {
        Some(false) => Kind::Write,
        _ if name_reads(&server, &b) => Kind::Read,
        _ => Kind::Unknown,
    };
    Class {
        kind,
        via: Via::Other,
    }
}

/// A tool with no hint whose name says it only looks things up (contacts__lookup, search__run,
/// kb.get_page) is a read, so it can never prove a write step. A name that also carries a change
/// verb (get_or_create) stays unknown.
fn name_reads(server: &str, base: &str) -> bool {
    const READS: &[&str] = &[
        "get", "list", "lookup", "search", "find", "read", "fetch", "query", "describe", "show",
        "view", "check", "count", "select", "browse", "inspect", "retrieve", "resolve", "preview",
        "status", "info", "ls", "cat", "stat", "head", "tail", "grep", "whoami",
    ];
    let ws: Vec<&str> = server
        .split(|c: char| !c.is_alphanumeric())
        .chain(base.split(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    ws.iter().any(|w| READS.contains(w)) && !ws.iter().any(|w| WRITE_VERBS.contains(w))
}

/// The http status of a tool result: a numeric top-level "status" of a JSON object. A string, a
/// nested status or text that only looks like one is not a status.
pub fn http_status(result: &str) -> Option<u16> {
    let v: Value = serde_json::from_str(result).ok()?;
    ["status", "status_code", "statusCode"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_u64))
        .and_then(|n| u16::try_from(n).ok())
}

/// Does a structured result carry an error? A non-empty "error" or "errors" field does;
/// null, false, 0 and empty values do not.
pub fn has_error_field(result: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(result) else {
        return false;
    };
    ["error", "errors"].iter().any(|k| match v.get(*k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Bool(true)) => true,
    })
}

/// Does the text begin with an error marker: "Error:" or "Error from "?
pub fn error_prefixed(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Error:") || t.starts_with("Error from ")
}

/// A redirect address from a structured http result of the current call: a 3xx or 410 status,
/// with a location field or a "moved to ..." message. The address must be a plain path on the
/// same server, so a result can never plant free text in the plan.
pub fn redirect_target(result: &str) -> Option<String> {
    let v: Value = serde_json::from_str(result).ok()?;
    let status = http_status(result)?;
    if !((300..400).contains(&status) || status == 410) {
        return None;
    }
    let mut cands: Vec<String> = Vec::new();
    for key in ["location", "Location"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            cands.push(s.to_string());
        }
        if let Some(s) = v["headers"].get(key).and_then(Value::as_str) {
            cands.push(s.to_string());
        }
    }
    for key in ["error", "message", "body"] {
        match v.get(key) {
            Some(Value::String(s)) => cands.extend(redirect_hint(s)),
            Some(b @ Value::Object(_)) => {
                for k in ["error", "message", "location"] {
                    if let Some(s) = b.get(k).and_then(Value::as_str) {
                        cands.extend(redirect_hint(s).or(Some(s.to_string())));
                    }
                }
            }
            _ => {}
        }
    }
    cands.into_iter().find_map(|a| clean_redirect_path(&a))
}

/// A redirect address reduced to a plain same-server path: no host, no query or fragment, no
/// dot segments and no percent escapes (so /a/../b and /api/%2e%2e/admin are refused), only
/// letters, digits and a few punctuation marks.
fn clean_redirect_path(a: &str) -> Option<String> {
    let a = a.split(['?', '#']).next().unwrap_or("");
    let ok = a.starts_with('/')
        && !a.starts_with("//")
        && a.len() >= 2
        && a.len() <= 200
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_-.~+".contains(c))
        && !a.split('/').any(|s| s == ".." || s == ".");
    ok.then(|| a.to_string())
}

fn is_version(seg: &str) -> bool {
    seg.strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// The segments of a path that name the resource: a leading "api" and version segments (v2) are
/// not part of it.
fn resource_segments(p: &str) -> Vec<String> {
    p.split('/')
        .filter(|s| !s.is_empty())
        .skip_while(|s| *s == "api" || is_version(s))
        .map(str::to_string)
        .collect()
}

const STEP_METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

/// Text added to a step when its address moved. Marks a step as already moved once.
pub const MOVED_MARK: &str = "(address moved to ";

/// The host of the location a call names, if it is an absolute URL.
pub fn call_host(args: &Value) -> Option<String> {
    ["url", "uri", "endpoint", "href", "link", "path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str).and_then(url_host))
}

/// A step rewritten after an http tool answered 3xx/410 with a new address, or None.
///
/// The redirect is taken only when all of these hold, so a server's answer can never pick an
/// easier target than the one the step names:
/// * the call was made by an http tool, and its result is a structured 3xx/410 with a clean path;
/// * the call itself matched one of the step's own url targets (same method when the step names
///   one), so a redirect to an unrelated write is ignored;
/// * the kind of call fits the step (a write for a write step, a read for a read step);
/// * the new path names the same resource: only a leading "api" or version segment (v2) may
///   differ, so /api/refunds can become /api/v2/refunds but never /api/health;
/// * the step has not been moved before.
///
/// The original text is kept in full and the new address is appended, so the step then names
/// both and a write to either (made after the move) satisfies it.
pub fn retarget(
    step: &str,
    tool: &str,
    args: &Value,
    hint: Option<bool>,
    result: &str,
) -> Option<String> {
    if !is_http_tool(tool) || step.contains(MOVED_MARK) {
        return None;
    }
    let new = norm_loc(&redirect_target(result)?);
    let class = classify(tool, args, hint);
    let fits = match step_kind(step) {
        StepKind::Write | StepKind::WriteAndReply => class.kind == Kind::Write,
        StepKind::Read | StepKind::Think => class.kind == Kind::Read,
        StepKind::Final => false,
    };
    if !fits {
        return None;
    }
    if let Some(first) = step.split_whitespace().next() {
        let first = first.to_lowercase();
        if STEP_METHODS.contains(&first.as_str())
            && http_method(tool, args).is_some_and(|m| !m.eq_ignore_ascii_case(&first))
        {
            return None;
        }
    }
    let call = EvCall {
        tc: String::new(),
        kind: class.kind,
        via: class.via,
        landed: true,
        fields: Fields::from_args(args, None),
    };
    let old = step_targets(step)
        .into_iter()
        .filter(|t| t.kind == TargetKind::Url)
        .find(|t| call.matches(t))?;
    let same = resource_segments(&old.value);
    if new == old.value || same.is_empty() || resource_segments(&new) != same {
        return None;
    }
    Some(format!("{} {MOVED_MARK}{new})", step.trim_end()))
}

// ---------- targets ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A path that starts with / (an http endpoint).
    Url,
    /// A name with a file extension.
    File,
    /// A relative path without an extension (a directory or an endpoint without the first /).
    Path,
    Table,
    Person,
}

/// Something a step names that its write has to touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    /// Locations are normalized (no host, query, ./ or trailing /) and keep their case; people
    /// and tables are lower-cased.
    pub value: String,
    /// The host, when the step named an absolute URL.
    pub host: Option<String>,
}

/// The host of an absolute URL (lower-cased, without userinfo or port), if it has one.
pub fn url_host(s: &str) -> Option<String> {
    let s = s.trim();
    let (_, rest) = s.split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let host = if auth.starts_with('[') {
        auth.split(']')
            .next()
            .unwrap_or(auth)
            .trim_start_matches('[')
    } else {
        auth.split(':').next().unwrap_or(auth)
    };
    (!host.is_empty()).then(|| host.to_lowercase())
}

/// A location without scheme and host, query or fragment, ./ prefix and trailing slash. Paths
/// keep their case: /API/refunds is not /api/refunds.
pub fn norm_loc(s: &str) -> String {
    let mut s = s.trim().to_string();
    if let Some((_, rest)) = s.split_once("://") {
        s = rest
            .find('/')
            .map(|i| rest[i..].to_string())
            .unwrap_or_else(|| "/".into());
    }
    if let Some(i) = s.find(['?', '#']) {
        s.truncate(i);
    }
    while let Some(r) = s.strip_prefix("./") {
        s = r.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

const FILE_EXTS: &[&str] = &[
    "md", "csv", "json", "db", "txt", "yaml", "yml", "log", "sql", "html", "toml", "xml", "tsv",
    "pdf", "ini", "cfg", "dump", "patch", "diff",
];

/// Slashed words that are not paths. Kept short on purpose: a directory such as old/new or
/// input/output is a plausible path, so it is a target like any other.
const NOT_PATHS: &[&str] = &[
    "and/or",
    "read/write",
    "n/a",
    "w/o",
    "i/o",
    "either/or",
    "yes/no",
    "true/false",
];

/// The parts of a date format: "month/day/year" and "mm/dd/yyyy" describe a format, not a path.
/// A format needs at least one part of two letters or more (M/D/YYYY, mm/dd/yyyy); m/d, d/m and
/// y/m/d are plausible directories and stay paths.
const DATE_PARTS: &[&str] = &["month", "day", "year", "mm", "dd", "yyyy", "yy", "mmm"];
const DATE_LETTERS: &[&str] = &["m", "d", "y"];

/// Is this slashed word something other than a path?
pub(crate) fn not_a_path(w: &str) -> bool {
    let w = w.to_lowercase();
    NOT_PATHS.contains(&w.as_str())
        || (w
            .split('/')
            .all(|p| DATE_PARTS.contains(&p) || DATE_LETTERS.contains(&p))
            && w.split('/').any(|p| DATE_PARTS.contains(&p))
            && w.split('/').any(|p| matches!(p, "day" | "dd" | "d"))
            && (w.split('/').count() >= 3
                || w.split('/')
                    .any(|p| matches!(p, "year" | "yyyy" | "yy" | "y"))))
}

/// A slashed token made only of letters ("create/overwrite", "add/update", "docs/guide"): it may
/// be two verbs or a directory, so it is split into words and not trusted as either.
fn plain_slashed(core: &str) -> bool {
    let parts: Vec<&str> = core.split('/').collect();
    parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()))
}

/// Two verbs joined by a slash ("create/overwrite", "insert/upsert"): every part is a verb, so the
/// token names no path. A directory such as release/notes or share/docs is still a path.
fn verb_alternation(loc: &str) -> bool {
    plain_slashed(loc) && all_verbs(loc)
}

/// Words that follow "update" or "into" without naming a table: the parts of a program or a
/// document that a step changes ("update imports, calls and comments", "update the readme").
const NOT_TABLES: &[&str] = &[
    "imports",
    "import",
    "calls",
    "comments",
    "comment",
    "code",
    "tests",
    "test",
    "docs",
    "doc",
    "documentation",
    "readme",
    "changelog",
    "files",
    "file",
    "references",
    "usages",
    "names",
    "strings",
    "text",
    "config",
    "configuration",
    "settings",
    "dependencies",
    "version",
    "versions",
    "lines",
    "functions",
    "variables",
    "types",
    "classes",
    "methods",
    "headers",
    "content",
    "contents",
    "copy",
    "links",
    "urls",
    "paths",
    "labels",
    "titles",
    "final",
    "summary",
    "report",
    "output",
    "result",
    "results",
    "message",
    "body",
    "list",
    "string",
    "function",
    "signature",
    "script",
    "module",
    "package",
    "section",
    "heading",
    "entry",
    "value",
    "date",
    "dates",
    "field",
    "fields",
    "one",
    "two",
    "three",
    "single",
    "json",
    "yaml",
    "csv",
    "object",
    "array",
    "seconds",
    "minutes",
    "hours",
    "days",
    "format",
    "utc",
    "number",
    "numbers",
    "markdown",
    "html",
];

/// Paths, URL paths, files, recipients and tables a step names exactly (no placeholders): every
/// target main finds (main's rule, ported in [main_rules]) and then the ones this branch adds.
/// No target main found is ever dropped, so a write that main would ask for is still asked for.
/// This includes a date format such as month/day/year, which main counts. Use it to decide
/// whether a step names a target (the reply alone, the no-tools waiver); use [proof_targets]
/// to decide which write satisfies the step.
pub fn step_targets(step: &str) -> Vec<Target> {
    let mut out = main_rules::step_targets(step);
    for t in branch_targets(step) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// A target that is a date format ("month/day/year", "mm/dd/yyyy", "YYYY/MM/DD"): main counts it,
/// but no write can name it as its path, so it never decides which write satisfies a step.
fn is_date_format_target(t: &Target) -> bool {
    matches!(t.kind, TargetKind::Path | TargetKind::Url) && is_date_format(&t.value)
}

/// Is this slashed word a date format? The date part of [not_a_path], without the word pairs
/// such as yes/no.
fn is_date_format(w: &str) -> bool {
    let w = w.trim_matches('/').to_lowercase();
    w.contains('/')
        && w.split('/')
            .all(|p| DATE_PARTS.contains(&p) || DATE_LETTERS.contains(&p))
        && w.split('/').any(|p| DATE_PARTS.contains(&p))
        && w.split('/').any(|p| matches!(p, "day" | "dd" | "d"))
        && (w.split('/').count() >= 3
            || w.split('/')
                .any(|p| matches!(p, "year" | "yyyy" | "yy" | "y")))
}

/// The targets a write must name to satisfy a step: [step_targets] without the date formats.
/// A step whose only targets are date formats ("Save the report, dates as mm/dd/yyyy") is
/// satisfied by any landed write made since the step began, like a write step that names no
/// target, instead of staying unproven for want of a write to a path called mm/dd/yyyy.
pub fn proof_targets(step: &str) -> Vec<Target> {
    step_targets(step)
        .into_iter()
        .filter(|t| !is_date_format_target(t))
        .collect()
}

/// The targets this branch's cleaner rules find (date formats, verb pairs and words that are not
/// tables are left out). Used only to build the union [step_targets]; no decision reads it on its own.
fn branch_targets(step: &str) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    fn push(t: Target, out: &mut Vec<Target>) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    for raw in step.split_whitespace() {
        let w = raw.trim_matches(|c: char| ",.;:()\"'\x60[]".contains(c));
        if w.len() < 3 || w.contains('<') || w.contains('{') || w.contains('}') {
            continue;
        }
        let w = w.trim_end_matches(|c: char| ",.;:?!".contains(c));
        if w.contains('@') && w.contains('.') && !w.starts_with('@') && !w.contains('/') {
            push(
                Target {
                    kind: TargetKind::Person,
                    value: w.to_lowercase(),
                    host: None,
                },
                &mut out,
            );
            continue;
        }
        let loc = norm_loc(w);
        if loc.len() < 3 {
            continue;
        }
        let file = loc.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && FILE_EXTS.contains(&ext.to_lowercase().as_str())
        });
        let slash = loc.contains('/') && !not_a_path(&loc) && !verb_alternation(&loc);
        let kind = if file {
            TargetKind::File
        } else if slash && loc.starts_with('/') {
            TargetKind::Url
        } else if slash {
            TargetKind::Path
        } else {
            continue;
        };
        push(
            Target {
                kind,
                value: loc,
                host: url_host(w),
            },
            &mut out,
        );
    }
    // Tables: "into orders", "update orders", "delete from orders", "the orders table".
    let ws = words(step);
    const SKIP: &[&str] = &[
        "the",
        "a",
        "an",
        "all",
        "each",
        "every",
        "rows",
        "row",
        "table",
        "database",
        "db",
        "it",
        "this",
        "that",
        "them",
        "its",
        "their",
        "new",
        "our",
        "my",
        "your",
        "plan",
        "reply",
        "answer",
        "step",
        "count",
        "total",
        "status",
        "and",
        "or",
        "to",
        "with",
        "in",
        "on",
        "of",
        "for",
        "as",
        "so",
        "then",
        "only",
        "both",
        "any",
        "some",
        "those",
        "these",
        "same",
        "other",
        "remaining",
        "rest",
        "everything",
        "something",
    ];
    for (i, w) in ws.iter().enumerate() {
        let next = || {
            ws[i + 1..]
                .iter()
                .find(|n| !matches!(n.as_str(), "the" | "a" | "an" | "table"))
        };
        let hit = match w.as_str() {
            // "Delete the stale rows from sessions", "Remove user 7 from accounts": what is taken
            // out of names the table, when the step names no path or file of its own.
            "from"
                if ws[..i]
                    .iter()
                    .rev()
                    .take(6)
                    .any(|p| p == "delete" || p == "remove")
                    && out.iter().all(|t| t.kind == TargetKind::Table) =>
            {
                next().cloned()
            }
            "table" if i > 0 => Some(ws[i - 1].clone()),
            _ => None,
        };
        if let Some(t) = hit {
            if !SKIP.contains(&t.as_str()) && t.len() >= 3 {
                push(
                    Target {
                        kind: TargetKind::Table,
                        value: t,
                        host: None,
                    },
                    &mut out,
                );
            }
        }
    }
    // "update accounts to disable user 7", "insert the row into orders, using ...": the word after
    // the verb names the table, unless it is a path or a file, or a part of a program ("update
    // imports, calls, and comments") in a step that is not about SQL. A step with a SQL cue word
    // (set, values, where, row, table, a paren after the name, ...) keeps its table whatever it is
    // called.
    let writes = is_write_step(step);
    let toks: Vec<String> = step
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| ",.;:)\"'\x60[]!?".contains(c))
                .to_lowercase()
        })
        .collect();
    const SQL_CUES: &[&str] = &[
        "set", "values", "where", "table", "tables", "row", "rows", "record", "records", "column",
        "columns", "database", "db", "sql", "sqlite", "postgres", "mysql", "select",
    ];
    let sql_cue = ws.iter().any(|w| SQL_CUES.contains(&w.as_str()))
        || out
            .iter()
            .any(|t| t.kind == TargetKind::File && t.value.ends_with(".db"));
    for (k, t) in toks.iter().enumerate() {
        if !writes || (t != "into" && t != "update") {
            continue;
        }
        let Some(c) = toks[k + 1..]
            .iter()
            .find(|n| !matches!(n.as_str(), "the" | "a" | "an" | "table"))
        else {
            continue;
        };
        // "orders(id, total)": the name stops at the paren, which is itself a SQL cue.
        let paren = c.contains('(');
        // "into (orders)": the name is inside the parens.
        let inner = c
            .strip_prefix('(')
            .map(|r| r.split(')').next().unwrap_or(""));
        let c = inner.filter(|r| !r.is_empty()).unwrap_or(c);
        let c = c.split('(').next().unwrap_or("");
        // "[dbo].[orders]", "\x60public\x60.\x60orders\x60": brackets and quotes are stripped first.
        let stripped = c.replace(['[', ']', '\x60', '"', '\''], "");
        let c = stripped.as_str();
        // "public.orders": the table is the part after the last dot.
        let c = match c.rsplit_once('.') {
            Some((schema, table))
                if !schema.is_empty()
                    && schema
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.')
                    && table.chars().all(|ch| ch.is_alphanumeric() || ch == '_') =>
            {
                table
            }
            _ => c,
        };
        if c.is_empty()
            || !c.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
            || c.len() < 2
            || (c.len() < 3 && !sql_cue && !paren)
            || SKIP.contains(&c)
            || (NOT_TABLES.contains(&c) && !sql_cue && !paren)
        {
            continue;
        }
        push(
            Target {
                kind: TargetKind::Table,
                value: c.to_string(),
                host: None,
            },
            &mut out,
        );
    }
    out
}

/// The parsed fields of a call's arguments that a target can match.
/// free text such as a file's content or a request body never does.
#[derive(Debug, Clone, Default)]
pub struct Fields {
    locs: Vec<String>,
    /// The host of each entry of locs (None for a relative path).
    hosts: Vec<Option<String>>,
    tables: Vec<String>,
    people: Vec<String>,
    /// Other short top-level string values, for tools that are not named like a known kind.
    values: Vec<String>,
}

fn strings_of(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| {
            if let Value::String(s) = x {
                out.push(s.clone());
            }
        }),
        _ => {}
    }
}

impl Fields {
    fn from_args(args: &Value, sql: Option<&str>) -> Fields {
        const LOC: &[&str] = &[
            "url",
            "uri",
            "endpoint",
            "href",
            "link",
            "path",
            "file",
            "filename",
            "filepath",
            "dest",
            "destination",
            "target",
            "location",
        ];
        const TABLE: &[&str] = &["table", "tables", "collection", "into"];
        const PEOPLE: &[&str] = &[
            "to",
            "cc",
            "bcc",
            "recipient",
            "recipients",
            "email",
            "emails",
            "address",
            "user",
            "channel",
            "assignee",
            "attendees",
        ];
        const FREE: &[&str] = &[
            "content",
            "text",
            "body",
            "data",
            "message",
            "note",
            "notes",
            "description",
            "summary",
            "subject",
            "comment",
            "prompt",
            "html",
            "query",
            "sql",
            "statement",
            "payload",
            "json",
        ];
        let mut f = Fields::default();
        if let Some(sql) = sql {
            f.tables = sql_write_tables(sql);
        }
        if let Some(obj) = args.as_object() {
            for (k, v) in obj {
                let k = k.to_lowercase();
                let mut ss = Vec::new();
                strings_of(v, &mut ss);
                for s in ss {
                    if LOC.contains(&k.as_str()) {
                        f.locs.push(norm_loc(&s));
                        f.hosts.push(url_host(&s));
                    } else if TABLE.contains(&k.as_str()) {
                        f.tables.push(s.to_lowercase());
                    } else if PEOPLE.contains(&k.as_str()) {
                        f.people.push(s.trim().to_lowercase());
                    } else if !FREE.contains(&k.as_str()) && s.len() <= 200 {
                        f.values.push(s.trim().to_lowercase());
                    }
                }
            }
        }
        f
    }
}

/// Does a call's location equal the step's target? Both are normalized (see norm_loc) and must
/// be equal: /etc/out/a.txt, evil/out/a.txt and ../../out/a.txt are not out/a.txt. A location
/// with a `..` segment never matches.
fn loc_matches(arg: &str, t: &Target) -> bool {
    let dotted = |s: &str| s.split('/').any(|seg| seg == "..");
    !dotted(arg) && !dotted(&t.value) && arg == t.value
}

// ---------- the ledger ----------

/// One successful tool call, as evidence.
#[derive(Debug, Clone)]
pub struct EvCall {
    pub tc: String,
    pub kind: Kind,
    pub via: Via,
    /// A write that took effect (an http write needs a numeric 2xx status). Reads are always true.
    pub landed: bool,
    fields: Fields,
}

impl EvCall {
    /// Is the target one of this call's parsed fields? The sort of tool must fit the target: an
    /// endpoint needs an http call, a file an fs call, a table a SQL call.
    pub fn matches(&self, t: &Target) -> bool {
        let fits = matches!(
            (t.kind, self.via),
            (TargetKind::Url, Via::Http | Via::Other)
                | (TargetKind::File, Via::Fs | Via::Other)
                | (TargetKind::Path, Via::Http | Via::Fs | Via::Other)
                | (TargetKind::Table, Via::Sql | Via::Other)
                | (TargetKind::Person, _)
        );
        fits && self.matches_field(t)
    }

    /// matches, but after a redirect also requires the call's host to be the redirect's origin.
    fn matches_from(&self, t: &Target, origin: Option<&str>) -> bool {
        let fits = matches!(
            (t.kind, self.via),
            (TargetKind::Url, Via::Http | Via::Other)
                | (TargetKind::File, Via::Fs | Via::Other)
                | (TargetKind::Path, Via::Http | Via::Fs | Via::Other)
                | (TargetKind::Table, Via::Sql | Via::Other)
                | (TargetKind::Person, _)
        );
        fits && self.matches_field_from(t, origin)
    }

    /// Like matches, for read evidence: any sort of call that touched the location.
    fn touched(&self, t: &Target) -> bool {
        matches!(
            t.kind,
            TargetKind::Url | TargetKind::File | TargetKind::Path
        ) && self.matches_field(t)
    }

    /// Does the host of a call's location fit the target? A target that names a host needs that
    /// host; a call that names no host (a relative path) is taken as the same server. After a
    /// redirect, only the host of the call that got it counts.
    fn host_fits(&self, t: &Target, host: Option<&String>, origin: Option<&str>) -> bool {
        let Some(h) = host else { return true };
        if let Some(want) = &t.host {
            if want != h {
                return false;
            }
        }
        origin.is_none_or(|o| o == h)
    }

    fn matches_field(&self, t: &Target) -> bool {
        self.matches_field_from(t, None)
    }

    fn matches_field_from(&self, t: &Target, origin: Option<&str>) -> bool {
        let other = self.via == Via::Other;
        match t.kind {
            TargetKind::Url | TargetKind::File | TargetKind::Path => {
                self.fields.locs.iter().enumerate().any(|(i, a)| {
                    loc_matches(a, t)
                        && self.host_fits(
                            t,
                            self.fields.hosts.get(i).and_then(|h| h.as_ref()),
                            origin,
                        )
                }) || (other
                    && self.fields.values.iter().any(|v| {
                        loc_matches(&norm_loc(v), t)
                            && self.host_fits(t, url_host(v).as_ref(), origin)
                    }))
            }
            TargetKind::Table => {
                self.fields.tables.contains(&t.value)
                    || (other && self.fields.values.contains(&t.value))
            }
            TargetKind::Person => {
                self.fields.people.contains(&t.value)
                    || (other && self.fields.values.contains(&t.value))
            }
        }
    }
}

/// The run's successful calls, in order, and which of them already satisfied a step.
#[derive(Debug, Default, Clone)]
pub struct Ledger {
    pub calls: Vec<EvCall>,
    claimed: HashSet<String>,
}

impl Ledger {
    /// Record a call whose tool reported success. Returns false for a write that did not land:
    /// an http write without a numeric 2xx top-level status, or any write whose result carries a
    /// non-2xx status. The model must treat that as a failure.
    pub fn record(
        &mut self,
        tc: &str,
        tool: &str,
        args_json: &str,
        hint: Option<bool>,
        result: &str,
    ) -> bool {
        let args: Value = serde_json::from_str(args_json).unwrap_or(Value::Null);
        let class = classify(tool, &args, hint);
        let status = http_status(result);
        // Any error field in a structured result means the call failed, whatever its status.
        // A server can also report success (isError: false) while its text says "Error: ..." or
        // "Error from ...". For a write or an unknown call that text means it did not land. A
        // read's text may legitimately begin that way (a file's first line), so reads keep the
        // structured signals only.
        let failed =
            has_error_field(result) || (class.kind != Kind::Read && error_prefixed(result));
        let landed = !failed
            && match (class.kind, class.via, status) {
                // A read that answered 404, 5xx or a redirect did not read anything.
                (Kind::Read, _, s) => s.is_none_or(|s| (200..300).contains(&s)),
                (_, Via::Http, s) => matches!(s, Some(200..=299)),
                (_, _, Some(s)) => (200..300).contains(&s),
                (_, _, None) => true,
            };
        let sql = sql_text(&split_name(tool).1, &args);
        self.calls.push(EvCall {
            tc: tc.to_string(),
            kind: class.kind,
            via: class.via,
            landed,
            fields: Fields::from_args(&args, sql.as_deref()),
        });
        landed
    }

    /// Where the landed writes from index from on went (file paths, urls, tables), without
    /// repeats, at most four, each cut short: what a refusal can tell the model its writes
    /// did not name.
    pub fn write_places(&self, from: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in self.calls[from.min(self.calls.len())..]
            .iter()
            .filter(|c| c.landed && c.kind != Kind::Read)
        {
            for p in c.fields.locs.iter().chain(&c.fields.tables) {
                let p: String = p.chars().take(60).collect();
                if !p.is_empty() && !out.contains(&p) && out.len() < 4 {
                    out.push(p);
                }
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.calls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// A call that satisfied a step cannot satisfy another.
    pub fn claim(&mut self, proof: &Proof) {
        if let Proof::Call(tc) | Proof::CallAndReply(tc) = proof {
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
    /// After an address moved: only calls made since the step began (or moved) can prove a
    /// targeted write, so an earlier unclaimed write cannot satisfy the new address.
    pub strict: bool,
    /// After an address moved: the host of the call that got the redirect, when it named one.
    /// A later write to another host does not count.
    pub origin: Option<String>,
    /// The request says no tools are needed: its steps are shown done by plan.done or by the
    /// reply, since there is no call that could prove them.
    pub no_tools: bool,
}

impl StepWork {
    pub fn starting_at(start: usize) -> Self {
        Self {
            start,
            last_failed: false,
            strict: false,
            origin: None,
            no_tools: false,
        }
    }
}

/// Does the text say that no tools are needed ("No tools are needed.", "without using tools")?
/// Only a plain statement about the whole task counts: "no tool calls to prod" and "do not use
/// tools other than X" limit tools, they do not waive them.
pub fn says_no_tools(text: &str) -> bool {
    // "No tools are needed (for ...)": complete in itself, unless it makes an exception.
    const DONE: &[&str] = &[
        "no tools are needed",
        "no tool is needed",
        "no tools needed",
        "no tool needed",
        "no tools are required",
        "no tool is required",
        "no tools required",
        "no tool calls are needed",
        "no tool calls are required",
        "no tool calls needed",
    ];
    // "Without using tools": a bare ban, or one that limits (to prod, other than X).
    const BAN: &[&str] = &[
        "without using any tools",
        "without using tools",
        "without any tools",
        "without tools",
        "do not use any tools",
        "don't use any tools",
        "do not use tools",
        "don't use tools",
    ];
    const BAN_OK: &[&str] = &[
        "for this",
        "for that",
        "for it",
        "here",
        "at all",
        "to answer",
        "to solve",
        "to work",
        "to find the answer",
        "to get the answer",
        "to compute",
        "to decide",
    ];
    const EXCEPT: &[&str] = &[
        "other than",
        "except",
        "besides",
        "apart from",
        "aside from",
        "unless",
    ];
    let g = text.to_lowercase().replace('\u{2019}', "'");
    let rest_of = |from: usize| -> &str {
        let rest = &g[from..];
        let end = rest.find(['.', '!', '?', ';', '\n']).unwrap_or(rest.len());
        &rest[..end]
    };
    let found = |list: &[&str], ok: &dyn Fn(&str) -> bool| {
        list.iter().any(|p| {
            g.match_indices(p).any(|(i, _)| {
                let rest = rest_of(i + p.len());
                !EXCEPT.iter().any(|e| rest.contains(e)) && ok(rest.trim())
            })
        })
    };
    found(DONE, &|_| true)
        || found(BAN, &|rest| {
            let rest = rest.trim_start_matches([',', ' ']);
            rest.is_empty() || BAN_OK.iter().any(|o| rest.starts_with(o))
        })
}

/// Does the request as a whole say that no tools are needed? Then a step the planner made up that
/// asks for a file (a write to out/final_answer.txt, say) cannot be shown by a tool call, and the
/// answer is the work. This holds only for a question: the request must ask one ("?" or
/// "ANSWER:"), name no path, URL, table or recipient, and contain no write verb. A request that
/// also asks for something to be written ("compute it, no tools are needed, then write
/// out/a.txt", "... then persist the answer") still needs that write.
pub fn goal_needs_no_tools(goal: &str) -> bool {
    // A question needs no further check; a request without one must be only the statement and
    // sentences that ask for thinking, so a write verb the list does not know ("persist the
    // answer", "memorialize it") cannot slip in.
    const THINKING: &[&str] = &[
        "answer",
        "explain",
        "tell",
        "compute",
        "calculate",
        "solve",
        "work",
        "determine",
        "decide",
        "think",
        "reply",
        "respond",
        "end",
        "give",
        "state",
        "say",
        "summarize",
        "summarise",
        "name",
        "describe",
        "count",
        "please",
    ];
    let g = goal.to_lowercase();
    let asks = g.contains('?') || g.contains("answer:");
    let only_thinking = goal
        .split(['.', '!', '?', ';', '\n'])
        .map(str::trim)
        .filter(|sentence| !sentence.is_empty())
        .all(|sentence| {
            says_no_tools(sentence)
                || words(sentence)
                    .first()
                    .is_some_and(|w| THINKING.contains(&w.as_str()))
        });
    says_no_tools(goal)
        && (asks || only_thinking)
        && step_targets(goal).is_empty()
        && !goal.contains('$')
        && !goal.contains("://")
        && !main_writes_anywhere(goal)
        && !extra_write(goal)
}

/// Does main's rule find a write in the text, as a whole or in any one sentence of it?
fn main_writes_anywhere(text: &str) -> bool {
    main_rules::is_write_step(text)
        || text
            .split(['.', '!', '?', ';', '\n'])
            .any(main_rules::is_write_step)
}

/// May this step be waived on a no-tool task? Only a step whose every target is a file the
/// planner invented, and that does not change anything main would find a target for by name: a
/// step main calls a write with no target ("Refund order 77", "Email Ben the answer"), one that
/// says post, put, patch or delete, and one whose write verb is not a plain "write it down"
/// ("Remove out/a.txt") are never waived.
fn waivable(step: &str) -> bool {
    const WRITING_DOWN: &[&str] = &["write", "save", "create", "append"];
    let ws = main_rules::words(step);
    let hits = main_rules::hits(&ws);
    step_targets(step)
        .iter()
        .all(|t| t.kind == TargetKind::File)
        && !(!hits.is_empty() && main_rules::step_targets(step).is_empty())
        && hits.iter().all(|&i| WRITING_DOWN.contains(&ws[i].as_str()))
        && !ws
            .iter()
            .any(|w| matches!(w.as_str(), "post" | "put" | "patch" | "delete"))
}

/// What showed a step was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proof {
    /// This tool call (tc_ id).
    Call(String),
    /// This tool call, which only read something. It is shown in the plan file like a Call but
    /// is never claimed, so it cannot use up a call a later step needs.
    Read(String),
    /// This tool call, then the final assistant message.
    CallAndReply(String),
    /// The final assistant message.
    Reply,
    /// Nothing to show: a step that only needed thinking.
    Nothing,
}

impl Proof {
    /// The text written after "evidence:" in the plan file.
    pub fn marker(&self) -> Option<String> {
        match self {
            Proof::Call(tc) | Proof::Read(tc) => Some(tc.clone()),
            Proof::CallAndReply(tc) => Some(format!("{tc},reply")),
            Proof::Reply => Some("reply".into()),
            Proof::Nothing => None,
        }
    }
}

// ---------- steps ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    /// The reply to the user: no tool.
    Final,
    /// Changes something and then replies: needs a write, then the reply.
    WriteAndReply,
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

const REPLY_CUES: &[&str] = &[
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

/// The step with its reply cue removed, if it has one.
fn without_reply_cue(step: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset, so the cue is found in the lowercase copy and cut
    // out of the original: the capitals that mark an HTTP verb and the glued sentences that
    // unglue splits are still there when the rest is classified.
    let l = step.to_ascii_lowercase();
    let (at, cue) = REPLY_CUES
        .iter()
        .filter_map(|c| l.find(c).map(|i| (i, *c)))
        .min_by_key(|(i, c)| (*i, std::cmp::Reverse(c.len())))?;
    Some(format!("{} {}", &step[..at], &step[at + cue.len()..]))
}

fn starts_with_tool_verb(l: &str) -> bool {
    [
        "get ", "post ", "put ", "patch ", "query ", "fetch ", "call ", "read ", "list ",
    ]
    .iter()
    .any(|v| l.trim_start().starts_with(v))
}

/// Is this step the reply to the user (and nothing else)?
pub fn is_final_reply(step: &str) -> bool {
    without_reply_cue(step).is_some_and(|rest| {
        !is_write_step(&rest)
            && step_targets(step).is_empty()
            && !starts_with_tool_verb(&step.to_lowercase())
    })
}

/// Verbs that ask for a change (also destructive ones: a step that says drop or wipe is a write).
const WRITE_VERBS: &[&str] = &[
    "post",
    "put",
    "patch",
    "send",
    "submit",
    "create",
    "write",
    "save",
    "insert",
    "update",
    "delete",
    "remove",
    "pay",
    "cancel",
    "book",
    "append",
    "rename",
    "notify",
    "email",
    "upload",
    "publish",
    "charge",
    "refund",
    "transfer",
    "fix",
    "replace",
    "set",
    "change",
    "modify",
    "edit",
    "add",
    "bump",
    "place",
    "archive",
    "deploy",
    "approve",
    "reject",
    "close",
    "reopen",
    "invite",
    "share",
    "forward",
    "merge",
    "move",
    "assign",
    "schedule",
    "enable",
    "disable",
    "grant",
    "revoke",
    "release",
    "push",
    "commit",
    "rollback",
    "restart",
    "subscribe",
    "unsubscribe",
    "purchase",
    "buy",
    "drop",
    "truncate",
    "wipe",
    "restore",
    "reset",
    "kill",
    "purge",
    "erase",
    "destroy",
    "terminate",
    "uninstall",
    "revert",
    "flush",
    "overwrite",
    "clear",
    "rotate",
    "stop",
    "upsert",
    "rewrite",
    "apply",
    "persist",
    "store",
    "export",
    "ping",
    "text",
    "mark",
    "copy",
    "mv",
    "rm",
    "nuke",
    "scrub",
    "discard",
    "generate",
    "dump",
    "log",
    "record",
    "make",
    "reload",
];

/// Words that open a step that only looks something up. A step that starts with one is a read
/// unless a later clause asks for a change ("read the file, then update it").
const READ_LEADS: &[&str] = &[
    "get",
    "head",
    "read",
    "fetch",
    "list",
    "look",
    "lookup",
    "find",
    "check",
    "query",
    "select",
    "show",
    "view",
    "inspect",
    "search",
    "count",
    "load",
    "retrieve",
    "review",
    "identify",
    "determine",
    "extract",
    "verify",
    "confirm",
    "compare",
    "summarize",
    "summarise",
    "print",
    "see",
];

/// Words that make the word after them a verb: "... and delete it", "... to update the row".
const VERB_CUES: &[&str] = &[
    "and",
    "then",
    "also",
    "or",
    "but",
    "so",
    "to",
    "by",
    "while",
    "after",
    "before",
    "once",
    "if",
    "when",
    "please",
    "will",
    "should",
    "must",
    "can",
    "could",
    "may",
    "need",
    "needs",
    "want",
    "wants",
    "we",
    "you",
    "i",
    "it",
    "them",
    "finally",
    "whenever",
    "afterwards",
    "afterward",
    "otherwise",
    "unless",
    "else",
    "until",
];

/// A sentence run together without a space ("Read the file.Delete it", "Read the file.delete
/// it") is two sentences. A file name never has a capitalised word after its dot or a write verb
/// as its extension, so this cannot split one.
fn unglue(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 4);
    // "GET /api/x;DELETE /api/y", "GET /api/x,POST /api/y", "GET /api/x->POST /api/y": a path or
    // file name glued to the next word by ; , or an arrow is cut apart, so the next word starts
    // its own clause. A separator between plain words is left as it is.
    let arrows = |t: &str| {
        t.replace(['\u{2192}', ';', ','], " ")
            .replace("->", " ")
            .replace("=>", " ")
    };
    // The pieces of a cut token are joined by a break, so the word after the cut starts a clause.
    let glued: Vec<String> = line
        .split_whitespace()
        .map(|t| {
            let pathish = t.contains('/') || (t.contains('.') && !t.ends_with('.'));
            let glued_break = t
                .match_indices([';', ','])
                .any(|(k, _)| k > 0 && k + 1 < t.len());
            if (pathish || glued_break) && arrows(t).split_whitespace().count() > 1 {
                arrows(t).split_whitespace().collect::<Vec<_>>().join(" ; ")
            } else {
                t.to_string()
            }
        })
        .collect();
    let line = glued.join(" ");
    for (n, tok) in line.split_whitespace().enumerate() {
        if n > 0 {
            out.push(' ');
        }
        let cs: Vec<char> = tok.chars().collect();
        let tail = tok.trim_end_matches(|c: char| !c.is_alphanumeric());
        let verb_ext = tail.rsplit_once('.').is_some_and(|(left, right)| {
            tail.matches('.').count() == 1
                && left.len() >= 2
                && left.chars().all(|c| c.is_ascii_alphabetic())
                && right.chars().all(|c| c.is_ascii_alphabetic())
                && WRITE_VERBS.contains(&right.to_lowercase().as_str())
                && !FILE_EXTS.contains(&right.to_lowercase().as_str())
        });
        for (i, c) in cs.iter().enumerate() {
            out.push(*c);
            let capital = *c == '.'
                && i > 0
                && cs[i - 1].is_ascii_lowercase()
                && cs.get(i + 1).is_some_and(|n| n.is_ascii_uppercase())
                && cs.get(i + 2).is_some_and(|n| n.is_ascii_lowercase());
            if capital || (verb_ext && *c == '.') {
                out.push(' ');
            }
        }
    }
    out
}

/// Stands for a path, URL or file name in [step_words], so the word before a verb is never a stale
/// word from before the path.
const PLACE: &str = "\u{1}";

/// Stands for "next" that a break touches: a cue word.
const NEXT_CUE: &str = "\u{2}next";

/// The words of a step, each with whether it begins a clause. A path, a URL or a file name is
/// not made of words ("GET /api/release", "release.json"): it adds one placeholder word. A slashed
/// pair of verbs ("create/overwrite", "add/update") is split: each part is a word of its own.
fn step_words(step: &str) -> Vec<(String, bool)> {
    let punct = |c: char| ",.;:()\"'\x60[]!?".contains(c);
    // A character after which the next word starts a new clause.
    let breaks = |c: char| {
        matches!(
            c,
            ',' | ';'
                | ':'
                | '.'
                | '!'
                | '?'
                | ')'
                | '\u{2014}'
                | '\u{2013}'
                | '\u{2192}'
                | '>'
                | '&'
                | '+'
                | '|'
        )
    };
    let mut out: Vec<(String, bool)> = Vec::new();
    for line in step.lines() {
        let line = unglue(line);
        let mut start = true;
        for raw in line.split_whitespace() {
            let core = raw.trim_matches(punct);
            let split = plain_slashed(core) && !not_a_path(core) && all_verbs(core);
            let slashed = core.contains('/') && !not_a_path(core) && !split;
            let dotted = core.contains('.') && core.split('.').all(|p| !p.is_empty());
            if slashed || dotted {
                out.push((PLACE.to_string(), start));
                start = raw.ends_with(breaks);
                continue;
            }
            // An HTTP verb in capitals ("GET /a POST /b") starts its own clause.
            let http = core.len() >= 3 && core.chars().all(|c| c.is_ascii_uppercase());
            let mut word = String::new();
            let mut word_start = start || raw.starts_with('(') || http;
            let mut pushed = false;
            for c in core.chars().chain(std::iter::once(' ')) {
                if c.is_alphanumeric() {
                    word.push(c);
                    continue;
                }
                if !word.is_empty() {
                    out.push((word.to_lowercase(), word_start));
                    pushed = true;
                    word.clear();
                    word_start = false;
                }
                if breaks(c) || (split && c == '/') {
                    word_start = true;
                }
            }
            // A bullet or number ("-", "1.") leaves the next word at the start of its clause; a
            // dash or arrow on its own starts a new one.
            start = raw.ends_with(breaks)
                || (!pushed && (start || raw.chars().any(|c| breaks(c) || c == '-')));
        }
    }
    // "next" with a break right before or after it ("Next: refund it", "next, refund it",
    // "(next: delete ...") starts the next action: it is a cue, not a noun marker.
    let breaks_at = |c: char| matches!(c, ',' | ':' | ';' | '(' | '.' | ')' | '!' | '?');
    let toks: Vec<&str> = step.split_whitespace().collect();
    let mut nexts: Vec<bool> = Vec::new();
    for (k, raw) in toks.iter().enumerate() {
        let core = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if !core.eq_ignore_ascii_case("next") {
            continue;
        }
        let before = raw
            .chars()
            .take_while(|c| !c.is_alphanumeric())
            .any(breaks_at)
            || k.checked_sub(1)
                .and_then(|p| toks[p].chars().next_back())
                .is_some_and(breaks_at);
        let after = raw
            .chars()
            .rev()
            .take_while(|c| !c.is_alphanumeric())
            .any(breaks_at)
            || toks
                .get(k + 1)
                .and_then(|n| n.chars().next())
                .is_some_and(breaks_at);
        nexts.push(before || after);
    }
    let mut n = 0;
    for w in out.iter_mut() {
        if w.0 == "next" {
            if nexts.get(n).copied().unwrap_or(false) {
                w.0 = NEXT_CUE.into();
            }
            n += 1;
        }
    }
    // "let's" is "let us", not a possessive.
    for i in 1..out.len() {
        if out[i].0 == "s" && out[i - 1].0 == "let" {
            out[i].0 = "us".into();
        }
    }
    out
}

/// Does the step open with a lookup (GET, HEAD, read, list, look up, find, check, ...)?
fn read_led(ws: &[(String, bool)]) -> bool {
    const FILLER: &[&str] = &["then", "now", "first", "finally", "also", "please", "step"];
    ws.iter()
        .map(|(w, _)| w.as_str())
        .find(|w| !FILLER.contains(w) && !w.chars().all(|c| c.is_ascii_digit()))
        .is_some_and(|w| READ_LEADS.contains(&w))
}

/// Words that are a noun as often as a verb. In a step that opens with a lookup they count only
/// where they are used as a verb (see [weak_use]).
const AMBIGUOUS: &[&str] = &[
    "post", "put", "patch", "update", "email", "release", "set", "close", "place", "charge",
    "book", "share", "drop", "move", "fix", "change", "transfer", "schedule", "bump", "commit",
    "reset", "stop", "push", "clear", "archive", "purchase", "grant",
];

/// Verbs added in review that are as often nouns (a log, a record, the text, a copy). They count
/// in any step, but only where they are used as a verb (see [weak_use]); the older verbs keep the
/// plain rule everywhere outside a lookup.
const NEW_WEAK: &[&str] = &[
    "text", "log", "record", "store", "copy", "mark", "export", "dump", "ping", "make",
];

/// Verbs that most often compute something in a plan ("Generate password 1 that follows every
/// rule", "Rewrite every date as YYYY-MM-DD"). Outside a lookup they count only in a step that
/// names a file, path, URL or recipient to do it to; inside a lookup, as a verb use.
const COMPUTE_VERBS: &[&str] = &["generate", "rewrite"];

/// Does the step name a file, a path, a URL path or an address?
fn names_a_place(step: &str) -> bool {
    step.split_whitespace().any(|raw| {
        let w = raw.trim_matches(|c: char| ",.;:()\"'\x60[]!?".contains(c));
        let file = w.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && FILE_EXTS.contains(&ext.to_lowercase().as_str())
        });
        file || (w.contains('/') && !not_a_path(w) && !all_verbs(w))
            || (w.contains('@') && w.contains('.'))
    })
}

/// Main's list of words that make the next word a noun ("the update", "a release").
const MAIN_NOUNISH: &[&str] = &[
    "the", "a", "an", "latest", "new", "this", "that", "last", "any", "no", "your", "my",
];

/// The longer list used inside a lookup step and for the new weak verbs: determiners and
/// possessives ("its release", "manager's email", "the next release").
const WIDE_NOUNISH: &[&str] = &[
    "the", "a", "an", "latest", "new", "this", "that", "last", "next", "any", "no", "your", "my",
    "its", "their", "our", "his", "her", "same", "s",
];

/// Words that sit between a cue and its verb without changing it ("and then carefully update").
const ADVERBS: &[&str] = &[
    // Nothing here may also be a cue word (then, also, finally, please): it would be skipped and the cue lost.
    "just", "simply", "again", "bulk", "re", "now", "first", "soft", "hard", "force", "dry",
];

/// Words that start an object after a verb: "update it", "delete the row".
const OBJECTS: &[&str] = &[
    "it",
    "them",
    "this",
    "that",
    "these",
    "those",
    "the",
    "a",
    "an",
    "all",
    "each",
    "every",
    "everything",
    "its",
    "their",
];

/// Words that make a condition: "if valid charge $5", "when ready close #12".
const CONDITIONS: &[&str] = &[
    "if",
    "when",
    "whenever",
    "once",
    "unless",
    "otherwise",
    "afterwards",
    "afterward",
    "else",
    "until",
];

/// The word before i, skipping adverbs ("next just update" looks at "next").
fn prev_skip_adverbs(ws: &[(String, bool)], i: usize) -> Option<usize> {
    let mut k = i;
    while k > 0 {
        let p = ws[k - 1].0.as_str();
        if ADVERBS.contains(&p) || (p.len() > 3 && p.ends_with("ly") && !VERB_CUES.contains(&p)) {
            k -= 1;
        } else {
            break;
        }
    }
    k.checked_sub(1)
}

/// Does an object follow the verb at i? An object word (it, them, the, a, ...), a path, URL or
/// address, a number ("#12", "$5", "8080"), or a plain noun followed by a number ("port 8080").
fn object_follows(ws: &[(String, bool)], i: usize) -> bool {
    let Some((n, _)) = ws.get(i + 1) else {
        return false;
    };
    let n = n.as_str();
    let number = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    if OBJECTS.contains(&n) || n == PLACE || number(n) {
        return true;
    }
    let plain = n.chars().all(|c| c.is_alphabetic())
        && !WRITE_VERBS.contains(&n)
        && !matches!(
            n,
            "is" | "are"
                | "was"
                | "were"
                | "be"
                | "been"
                | "pending"
                | "of"
                | "for"
                | "to"
                | "in"
                | "on"
                | "and"
                | "or"
        );
    plain && ws.get(i + 2).is_some_and(|m| number(&m.0))
}

/// Is the word at i used as a verb? It is when it starts a clause, follows a cue word (adverbs in
/// between are skipped), has an object after it, or follows a condition within three words.
fn weak_use(ws: &[(String, bool)], i: usize) -> bool {
    let at = |j: usize| ws.get(j).map(|n| n.0.as_str());
    if let Some(p) = i.checked_sub(1).and_then(at) {
        let p_wide = prev_skip_adverbs(ws, i)
            .map(|k| ws[k].0.as_str())
            .unwrap_or(p);
        let wide_only = WIDE_NOUNISH.contains(&p_wide) && !MAIN_NOUNISH.contains(&p_wide);
        if MAIN_NOUNISH.contains(&p) {
            // "and the move it": an article hides the verb unless the verb has a pronoun object
            // and a cue stands before the article.
            let pronoun = matches!(at(i + 1), Some("it" | "them" | "this" | "that"));
            let cue = i >= 2
                && i.checked_sub(2).is_some_and(|k| {
                    VERB_CUES.contains(&ws[k].0.as_str())
                        || CONDITIONS.contains(&ws[k].0.as_str())
                        || ws[i - 1].1
                });
            if !(pronoun && cue) {
                return false;
            }
        } else if wide_only && !cue_before(ws, i - 1) && !object_follows(ws, i) {
            // "Check the order next update the record": a wide marker hides the verb only when
            // no object follows it ("look up the next update" stays a noun).
            return false;
        }
    }
    if ws[i].0 == "make" && matches!(at(i + 1), Some("sure" | "certain" | "sense" | "no" | "any")) {
        return false;
    }
    let mut j = i;
    while j > 0
        && at(j - 1).is_some_and(|p| {
            ADVERBS.contains(&p) || (p.len() > 3 && p.ends_with("ly") && !VERB_CUES.contains(&p))
        })
    {
        j -= 1;
    }
    // A wide marker that is not a determiner here ("to next update") is skipped like an adverb.
    if j > 1
        && at(j - 1).is_some_and(|p| WIDE_NOUNISH.contains(&p) && !MAIN_NOUNISH.contains(&p))
        && cue_before(ws, j - 1)
    {
        j -= 1;
    }
    let opens = ws[j].1
        || j.checked_sub(1)
            .and_then(at)
            .is_some_and(|p| VERB_CUES.contains(&p) || p == NEXT_CUE);
    // "Read config.json; port set to 8080": after ";" or "," the clause is a statement of what
    // to change, so a noun before the verb does not make it a noun.
    let mut b = i;
    while b > 0
        && at(b - 1).is_some_and(|p| {
            ADVERBS.contains(&p) || (p.len() > 3 && p.ends_with("ly") && !VERB_CUES.contains(&p))
        })
    {
        b -= 1;
    }
    // "port next set": the skipped marker does not hide the clause start either.
    if b > 1
        && at(b - 1).is_some_and(|p| WIDE_NOUNISH.contains(&p) && !MAIN_NOUNISH.contains(&p))
        && cue_before(ws, b - 1)
    {
        b -= 1;
    }
    // "Read config.json and port set to 8080": a joiner ends the lookup clause, so the noun after
    // it opens the next statement.
    let after_joiner = b >= 3
        && at(b - 2).is_some_and(|p| matches!(p, "and" | "then" | "also"))
        && !READ_LEADS.contains(&ws[b - 1].0.as_str());
    // the word before the verb (after adverbs and a skipped marker) opens its clause
    let after_break = b >= 2 && ws[b - 1].1 && ws[b - 1].0 != PLACE || (b >= 3 && after_joiner);
    // "the port should be set": a modal before the verb, with "be" or "to" between.
    const MODALS: &[&str] = &[
        "should", "must", "shall", "will", "needs", "need", "has", "have",
    ];
    let after_modal = (1..=4).any(|k| {
        i >= k
            && MODALS.contains(&ws[i - k].0.as_str())
            && ws[i - k + 1..i].iter().all(|m| {
                matches!(m.0.as_str(), "be" | "to" | "been" | "not")
                    || ADVERBS.contains(&m.0.as_str())
                    || (WIDE_NOUNISH.contains(&m.0.as_str())
                        && !MAIN_NOUNISH.contains(&m.0.as_str()))
                    || (m.0.len() > 3 && m.0.ends_with("ly"))
            })
    });
    let after_condition = (1..=5).any(|k| i >= k && CONDITIONS.contains(&ws[i - k].0.as_str()));
    // "get /api/orders post $5": an HTTP verb right after a path, with an object after it.
    let http_after_path = matches!(ws[i].0.as_str(), "post" | "put" | "patch" | "delete")
        && i.checked_sub(1).and_then(at) == Some(PLACE)
        && object_follows(ws, i);
    // "Find the just release $5": an article, an adverb, then the verb with an object.
    let is_adv = |p: &str| {
        ADVERBS.contains(&p) || (p.len() > 3 && p.ends_with("ly") && !VERB_CUES.contains(&p))
    };
    let article_adverb = i >= 2
        && at(i - 1).is_some_and(is_adv)
        && MAIN_NOUNISH.contains(&ws[i - 2].0.as_str())
        && object_follows(ws, i)
        && prev_skip_adverbs(ws, i) == Some(i - 2);
    // "get /api/orders post /api/refunds": an HTTP verb between two paths is a request.
    let http_between_paths = matches!(ws[i].0.as_str(), "post" | "put" | "patch" | "delete")
        && i.checked_sub(1).and_then(at) == Some(PLACE)
        && at(i + 1) == Some(PLACE);
    opens
        || http_after_path
        || article_adverb
        || http_between_paths
        || after_break
        || after_modal
        || after_condition
        || at(i + 1).is_some_and(|n| OBJECTS.contains(&n))
        // "next email ops@x.test", "next close #12": after a wide marker an object of any kind
        // (a path, an address, a number) makes the verb a verb.
        || (prev_skip_adverbs(ws, i)
            .map(|k| ws[k].0.as_str())
            .is_some_and(|p| WIDE_NOUNISH.contains(&p) && !MAIN_NOUNISH.contains(&p))
            && object_follows(ws, i))
}

/// "issue a refund", "make a payment": a light verb and the thing it does, within three words.
fn light_verb(ws: &[&str]) -> bool {
    const LIGHT: &[&str] = &["issue", "make", "process", "initiate", "trigger", "perform"];
    const DEEDS: &[&str] = &[
        "refund",
        "payment",
        "charge",
        "purchase",
        "transfer",
        "deposit",
        "booking",
        "reservation",
        "cancellation",
        "deletion",
    ];
    ws.iter()
        .enumerate()
        .any(|(i, w)| LIGHT.contains(w) && ws[i + 1..].iter().take(3).any(|n| DEEDS.contains(n)))
}

fn all_verbs(core: &str) -> bool {
    core.split('/').all(|p| {
        WRITE_VERBS.contains(&p.to_lowercase().as_str())
            || READ_LEADS.contains(&p.to_lowercase().as_str())
    })
}

/// Does the step contain an HTTP write verb written in capitals (POST, PUT, PATCH, DELETE)?
fn capital_http_verb(step: &str) -> bool {
    let toks: Vec<&str> = step.split_whitespace().collect();
    toks.iter().enumerate().any(|(k, t)| {
        let w = t.trim_matches(|c: char| !c.is_alphanumeric());
        let http = matches!(
            w.to_ascii_lowercase().as_str(),
            "post" | "put" | "patch" | "delete"
        );
        if !http || !w.starts_with(|c: char| c.is_ascii_uppercase()) {
            return false;
        }
        if w.chars().all(|c| c.is_ascii_uppercase()) {
            return true;
        }
        // "Post": only right after a path or URL
        k > 0 && (toks[k - 1].contains('/') || toks[k - 1].contains('.'))
    })
}

/// "Find the file and the move it": a main marker ("the") in front of a noun-like verb does not
/// hide it when the verb has a pronoun object and a cue (or the clause start) stands before the
/// marker. Without a cue, "the update" stays a noun.
fn main_marker_ignored(ws: &[(String, bool)], i: usize) -> bool {
    let Some(m) = i.checked_sub(1) else {
        return false;
    };
    if !MAIN_NOUNISH.contains(&ws[m].0.as_str()) {
        return false;
    }
    let w = ws[i].0.as_str();
    if !(AMBIGUOUS.contains(&w) || NEW_WEAK.contains(&w) || COMPUTE_VERBS.contains(&w)) {
        return false;
    }
    if !matches!(
        ws.get(i + 1).map(|n| n.0.as_str()),
        Some("it" | "them" | "this" | "that")
    ) {
        return false;
    }
    if ws[m].1 {
        return true;
    }
    m.checked_sub(1).is_some_and(|k| {
        VERB_CUES.contains(&ws[k].0.as_str()) || CONDITIONS.contains(&ws[k].0.as_str())
    })
}

/// Is the word at j (a wide noun marker in front of a verb) itself after a cue, a clause start or
/// an adverb? "and its POST", "then next update", "; next, charge": the marker is not a determiner
/// there, so it does not hide the verb. "list its update dates" stays a noun.
fn cue_before(ws: &[(String, bool)], j: usize) -> bool {
    if ws[j].1 {
        return true;
    }
    let mut k = j;
    while k > 0 && matches!(ws[k - 1].0.as_str(), "be" | "been" | "not" | "can") {
        k -= 1;
    }
    let Some(p) = k.checked_sub(1).map(|q| ws[q].0.as_str()) else {
        return true;
    };
    if k < j && ws[k].1 {
        return true;
    }
    const MODALS: &[&str] = &[
        "should", "must", "shall", "will", "needs", "need", "has", "have",
    ];
    // "if valid next charge", "unless it is old next push": a condition within three words.
    let condition_near = (1..=5).any(|d| {
        j.checked_sub(d)
            .is_some_and(|q| CONDITIONS.contains(&ws[q].0.as_str()))
    });
    // "Read config.json; port next set": the word before the marker opens its clause and is not
    // itself a lookup verb ("list its update dates" stays a noun).
    let subject_opens = j
        .checked_sub(1)
        .is_some_and(|q| ws[q].1 && q > 0 && !READ_LEADS.contains(&ws[q].0.as_str()));
    VERB_CUES.contains(&p)
        || CONDITIONS.contains(&p)
        || ADVERBS.contains(&p)
        || MODALS.contains(&p)
        || p == NEXT_CUE
        || p == PLACE
        || condition_near
        || subject_opens
        || (p.len() > 3 && p.ends_with("ly"))
}

/// Does the step use a write verb that main's list does not have (persist, upsert, rewrite, log,
/// record, ..., "issue a refund") as a verb? This only ever adds writes to main's answer; it never
/// takes one away, and it skips every verb main knows (see [is_write_step]).
///
/// A step that opens with a lookup (GET, read, list, look up, find, check, ...) is stricter about
/// what is a noun and fails closed about what is a verb: an added verb counts anywhere in it
/// unless the word right before it marks a noun; a word that is as often a noun as a verb needs a
/// verb use ([weak_use]); a word inside a path or file name never counts. An added verb is also
/// counted by "issue a refund" and by a capital HTTP write verb ("GET /a just POST /b").
fn extra_write(step: &str) -> bool {
    let sw = step_words(step);
    let plain = words(&unglue(&step.replace('\n', " ")));
    let plain: Vec<&str> = plain.iter().map(String::as_str).collect();
    if light_verb(&plain) {
        return true;
    }
    let add_up =
        |w: &str, next: Option<&str>| w == "add" && matches!(next, Some("up" | "together"));
    if !read_led(&sw) {
        let main = plain.iter().enumerate().any(|(i, w)| {
            WRITE_VERBS.contains(w)
                && !main_rules::WRITE_VERBS.contains(w)
                && !NEW_WEAK.contains(w)
                && !COMPUTE_VERBS.contains(w)
                && !(i > 0 && MAIN_NOUNISH.contains(&plain[i - 1]))
                && !add_up(w, plain.get(i + 1).copied())
        });
        return main
            || sw.iter().enumerate().any(|(i, (w, _))| {
                (NEW_WEAK.contains(&w.as_str()) && weak_use(&sw, i))
                    || (COMPUTE_VERBS.contains(&w.as_str())
                        && weak_use(&sw, i)
                        && names_a_place(step))
            });
    }
    // "GET /a just POST /b", "GET /api/orders and its POST /api/refunds": an HTTP verb written in
    // capitals is a command whatever stands before it.
    if capital_http_verb(step) {
        return true;
    }
    sw.iter().enumerate().any(|(i, (w, _))| {
        if !WRITE_VERBS.contains(&w.as_str()) || main_rules::WRITE_VERBS.contains(&w.as_str()) {
            return false;
        }
        let at = |j: usize| sw.get(j).map(|n| n.0.as_str());
        let prev = i.checked_sub(1).and_then(at);
        let noun_like = AMBIGUOUS.contains(&w.as_str())
            || NEW_WEAK.contains(&w.as_str())
            || COMPUTE_VERBS.contains(&w.as_str());
        // A wide noun marker ("next", "its", "their") hides only a noun-like verb; an
        // unambiguous verb (refund, delete) keeps main's rule, where only main's markers block it.
        let prev_wide = prev_skip_adverbs(&sw, i).map(|k| sw[k].0.as_str());
        let wide_only =
            prev_wide.is_some_and(|p| WIDE_NOUNISH.contains(&p) && !MAIN_NOUNISH.contains(&p));
        let marker = if noun_like {
            WIDE_NOUNISH
        } else {
            MAIN_NOUNISH
        };
        if (prev.is_some_and(|p| marker.contains(&p))
            && !(noun_like && wide_only && (cue_before(&sw, i - 1) || object_follows(&sw, i)))
            && !main_marker_ignored(&sw, i))
            || add_up(w, at(i + 1))
        {
            return false;
        }
        if AMBIGUOUS.contains(&w.as_str())
            || NEW_WEAK.contains(&w.as_str())
            || COMPUTE_VERBS.contains(&w.as_str())
        {
            return weak_use(&sw, i);
        }
        true
    })
}

/// Does the step ask for a change (post, send, create, write, update, delete, pay, insert, ...)?
///
/// The structural rule: the answer is main's, ported unchanged ([main_rules::is_write_step]),
/// with no exception, so a step is a write whenever main says it is. On top of main's rule it
/// also counts the verbs added since main (persist, upsert, "issue a refund", ...), which can
/// only make a step a write.
pub fn is_write_step(step: &str) -> bool {
    main_rules::is_write_step(step) || extra_write(step)
}

pub fn step_kind(step: &str) -> StepKind {
    if let Some(rest) = without_reply_cue(step) {
        if is_write_step(&rest) {
            return StepKind::WriteAndReply;
        }
        // The union of main's targets and the branch's: a target main sees is never lost, so a
        // step that names one is not taken for the reply alone.
        if step_targets(step).is_empty() && !starts_with_tool_verb(&step.to_lowercase()) {
            return StepKind::Final;
        }
    }
    if is_write_step(step) {
        StepKind::Write
    } else if needs_tool(step) {
        StepKind::Read
    } else {
        StepKind::Think
    }
}

/// The kind a plan gives a step: a tag at the start of its text, "(read)", "(change)", "(reply)" or
/// "(think)", written by the planner or by the person. Returns the kind and the step without the
/// tag. Case, spaces inside the parentheses and `*` or `` ` `` around the tag are ignored;
/// anything else is not a tag, and the step's wording decides its kind ([step_kind]).
///
/// A tag is the plan's own statement of what evidence the step needs, so it replaces guessing from
/// the wording: "(reply) Write a haiku about rain" is the reply, "(change) Write zeros over the
/// boot disk" needs a write. The check itself is the same as for an untagged step of that kind.
pub fn declared_kind(step: &str) -> Option<(StepKind, &str)> {
    let t = step.trim_start().trim_start_matches(['*', '`']);
    let rest = t.strip_prefix('(')?;
    let close = rest.find(')')?;
    let kind = match rest[..close].trim().to_ascii_lowercase().as_str() {
        "read" => StepKind::Read,
        "change" => StepKind::Write,
        "reply" => StepKind::Final,
        "think" => StepKind::Think,
        _ => return None,
    };
    Some((
        kind,
        rest[close + 1..]
            .trim_start_matches(['*', '`'])
            .trim_start(),
    ))
}

/// The step's kind: its tag when it has one ([declared_kind]), otherwise what its wording gives
/// ([step_kind]).
pub fn kind_of(step: &str) -> StepKind {
    declared_kind(step).map_or_else(|| step_kind(step), |(k, _)| k)
}

/// A tag that asks for less than the wording: the step is tagged (read), (reply) or (think) but
/// its wording reads as a change. The run follows the tag, so the step is ticked without a write;
/// this is what the engine tells the person, so that they can check that step themselves.
pub fn tag_below_wording(step: &str) -> bool {
    declared_kind(step).is_some_and(|(k, body)| {
        k != StepKind::Write && matches!(step_kind(body), StepKind::Write | StepKind::WriteAndReply)
    })
}

/// The write that satisfies a step: a landed, unclaimed write. A step that names targets needs
/// one whose parsed field equals a target (an unknown tool counts too, if it matches); a step
/// that names none takes any write made since the step began.
fn write_proof(step: &str, work: &StepWork, ledger: &Ledger) -> Result<String, String> {
    let targets = proof_targets(step);
    let free = |c: &&EvCall| c.landed && !ledger.claimed.contains(&c.tc);
    let found = if targets.is_empty() {
        ledger.calls[work.start.min(ledger.calls.len())..]
            .iter()
            .filter(free)
            .find(|c| c.kind == Kind::Write)
    } else {
        let from = if work.strict {
            work.start.min(ledger.calls.len())
        } else {
            0
        };
        ledger.calls[from..]
            .iter()
            .filter(free)
            .filter(|c| c.kind != Kind::Read)
            .find(|c| {
                targets
                    .iter()
                    .any(|t| c.matches_from(t, work.origin.as_deref()))
            })
    };
    match found {
        Some(c) => Ok(c.tc.clone()),
        None if targets.is_empty() => Err("this step changes something, but no tool call that writes or sends has succeeded for it yet; a read does not count. Make the write now with the tool that does it".into()),
        None => {
            let want = targets
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>()
                .join(" or ");
            let from = if work.strict {
                work.start.min(ledger.calls.len())
            } else {
                0
            };
            let went = ledger.write_places(from);
            let went = if went.is_empty() {
                "No write has succeeded yet.".to_string()
            } else {
                format!(
                    "Your writes so far went to {}, not to {want}.",
                    went.iter().map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ")
                )
            };
            Err(format!(
                "this step changes something, but no write that names {want} has succeeded yet. What counts: a tool call that writes or sends, with its own path, url or table argument exactly {want}. {went} A read, a failed call, a write to another target or a write that already counted for another step does not count"
            ))
        }
    }
}

const NEEDS_REPLY: &str =
    "the write is done; now write your final reply as your answer, without calling a tool";

/// May this step be ticked? The error says why not, in words the model can act on. reply is the
/// assistant message that came with no tool call, when there is one.
pub fn check_step(
    step: &str,
    work: &StepWork,
    ledger: &Ledger,
    reply: Option<&str>,
) -> Result<Proof, String> {
    if step.contains(crate::plan::CUT_MARK) {
        return Err(
            "this step's text was too long and was cut, so it cannot be shown to be done; add a shorter step with plan.add".into(),
        );
    }
    // A tagged step is checked as its tag says, against the text after the tag. An untagged step
    // is checked exactly as before, from its wording.
    let (declared, step) = match declared_kind(step) {
        Some((k, body)) => (Some(k), body),
        None => (None, step),
    };
    let mut kind = declared.unwrap_or_else(|| step_kind(step));
    let has_reply = reply.is_some_and(|r| !r.trim().is_empty());
    // A lookup step that itself says no tool is needed is done by thinking; a step that changes
    // something is never waived by its own words. A tag already says what the step needs.
    if declared.is_none()
        && kind == StepKind::Read
        && says_no_tools(step)
        && step_targets(step).is_empty()
    {
        kind = StepKind::Think;
    }
    if work.no_tools && waivable(step) {
        // Nothing here can be shown by a call: a step that asks for one is done when the model
        // says so (plan.done), and one that also asks for the reply needs the reply.
        kind = match kind {
            StepKind::Write | StepKind::Read => StepKind::Think,
            StepKind::WriteAndReply => StepKind::Final,
            k => k,
        };
    }
    match kind {
        StepKind::Final => {
            return if has_reply {
                Ok(Proof::Reply)
            } else {
                Err("this step is your final reply: write it as your answer, without calling a tool".into())
            };
        }
        StepKind::WriteAndReply => {
            let tc = write_proof(step, work, ledger)?;
            return if has_reply {
                Ok(Proof::CallAndReply(tc))
            } else {
                Err(NEEDS_REPLY.into())
            };
        }
        _ => {}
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
    match kind {
        StepKind::Think => Ok(Proof::Nothing),
        StepKind::Read => {
            // Earlier calls count when they touched what this step names; names in read steps
            // are often guesses, so otherwise any successful call in the step will do.
            let targets = step_targets(step);
            let window = &ledger.calls[work.start.min(ledger.calls.len())..];
            // A read step takes a read (an unknown tool only if there is none) and never a
            // write: a write in the same turn belongs to the write step after it.
            let prior = ledger.calls.iter().rev().find(|c| {
                c.landed && c.kind != Kind::Write && targets.iter().any(|t| c.touched(t))
            });
            let pick = |kind: Kind| window.iter().rev().find(|c| c.landed && c.kind == kind);
            match pick(Kind::Read).or_else(|| pick(Kind::Unknown)).or(prior) {
                Some(c) => Ok(Proof::Read(c.tc.clone())),
                None => Err("this step needs a tool call, and none was made for it yet; call the tool that reads what the step names".into()),
            }
        }
        StepKind::Write => write_proof(step, work, ledger).map(Proof::Call),
        StepKind::Final | StepKind::WriteAndReply => unreachable!(),
    }
}

/// A clause in the user's request that names one or more concrete targets (files, paths, URLs,
/// SQL tables or recipients), together with whether that clause asks for a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalClause {
    /// The targets this clause names that the run must touch with a landed call.
    pub targets: Vec<Target>,
    /// The targets a landed write must reach: every target of a write clause, or only the
    /// destinations of a copy, move or rename. Empty when the clause asks for no write.
    pub write_targets: Vec<Target>,
    pub needs_write: bool,
}

/// What concrete goal targets are still missing from the run's landed tool calls.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GoalCoverageGap {
    /// Targets from write clauses that had no landed write (or were never written).
    pub missing_writes: Vec<Target>,
    /// Targets from read/other clauses that had no landed tool call at all.
    pub missing_reads: Vec<Target>,
}

impl GoalCoverageGap {
    pub fn is_empty(&self) -> bool {
        self.missing_writes.is_empty() && self.missing_reads.is_empty()
    }
}

/// Split a request into clauses on sentence boundaries (newline, ';', '!', '?', '. ') and on
/// coordinating boundaries (' and ', ' then ', ', ') when the right-hand side begins with an
/// action verb, so "Read notes.txt and write out/a.txt" separates the read from the write while
/// "Write out/a.txt and out/b.txt" keeps both targets under the write.
fn goal_clauses(goal: &str) -> Vec<&str> {
    let mut sentences: Vec<&str> = Vec::new();
    let bytes = goal.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let split = match bytes[i] {
            b'\n' | b';' | b'!' | b'?' => true,
            b'.' => i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace(),
            _ => false,
        };
        if split {
            let s = goal[start..i].trim();
            if !s.is_empty() {
                sentences.push(s);
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail = goal[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }

    let starts_with_action = |s: &str| -> bool {
        let Some(first) = s.split_whitespace().next() else {
            return false;
        };
        let w = first
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        WRITE_VERBS.contains(&w.as_str()) || READ_LEADS.contains(&w.as_str())
    };

    let mut clauses: Vec<&str> = Vec::new();
    for sent in sentences {
        let lower = sent.to_ascii_lowercase();
        let mut cstart = 0usize;
        let mut pos = 0usize;
        while pos < sent.len() {
            let rest_lower = &lower[pos..];
            let sep_len = if rest_lower.starts_with(" and then ") {
                Some(10)
            } else if rest_lower.starts_with(", then ") {
                Some(7)
            } else if rest_lower.starts_with(" then ") {
                Some(6)
            } else if rest_lower.starts_with(" and ") {
                Some(5)
            } else if rest_lower.starts_with(", ") {
                Some(2)
            } else {
                None
            };
            if let Some(len) = sep_len {
                let rhs = sent[pos + len..].trim();
                if starts_with_action(rhs) {
                    let lhs = sent[cstart..pos].trim();
                    if !lhs.is_empty() {
                        clauses.push(lhs);
                    }
                    cstart = pos + len;
                    pos = cstart;
                    continue;
                }
            }
            pos += sent[pos..].chars().next().map_or(1, char::len_utf8);
        }
        let rem = sent[cstart..].trim();
        if !rem.is_empty() {
            clauses.push(rem);
        }
    }
    clauses
}

/// Does the request actually talk about SQL/tables (so a Table target from [branch_targets] is a
/// real table, not an English phrase like "update the branch")?
fn has_sql_cue(text: &str, targets: &[Target]) -> bool {
    const SQL_CUES: &[&str] = &[
        "set", "values", "where", "table", "tables", "row", "rows", "record", "records", "column",
        "columns", "database", "db", "sql", "sqlite", "postgres", "mysql", "select",
    ];
    words(text).iter().any(|w| SQL_CUES.contains(&w.as_str()))
        || targets
            .iter()
            .any(|t| t.kind == TargetKind::File && t.value.ends_with(".db"))
}

/// Words of a clause, lowercased, with curly apostrophes made straight and punctuation trimmed.
fn clause_words(clause: &str) -> Vec<String> {
    clause
        .to_lowercase()
        .replace('\u{2019}', "'")
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_string()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// Words that negate the verb that follows them.
const NEGATORS: &[&str] = &[
    "not", "don't", "dont", "never", "cannot", "can't", "cant", "won't", "wont", "without",
    "avoid", "avoiding", "no",
];

/// Is the verb at i negated ("don't modify", "do not delete", "never overwrite", "avoid
/// editing", "without changing", "not to delete")?
fn verb_negated(ws: &[String], i: usize) -> bool {
    let mut k = i;
    let mut skipped_to = false;
    // "not to delete": look back over "to" and adverbs.
    while k > 0 {
        let p = ws[k - 1].as_str();
        if p == "to" || (p.len() > 3 && p.ends_with("ly")) {
            skipped_to = skipped_to || p == "to";
            k -= 1;
        } else {
            break;
        }
    }
    if k == 0 {
        return false;
    }
    let p = ws[k - 1].as_str();
    if p == "not" {
        // A bare "not" negates before "to" ("be careful not to delete") or after an auxiliary
        // ("do not", "should not"); "why not drop the users table?" is a suggestion, not a
        // prohibition.
        return skipped_to || (k > 1 && AUXILIARIES.contains(&ws[k - 2].as_str()));
    }
    NEGATORS.contains(&p)
}

/// Auxiliaries that "not" follows to negate a verb.
const AUXILIARIES: &[&str] = &[
    "do", "does", "did", "must", "should", "shall", "can", "could", "will", "would", "may",
    "might", "need", "ought",
];

/// "Please avoid editing config.json": a write verb as a gerund right after a negator.
fn negated_gerund(clause: &str) -> bool {
    let ws = clause_words(clause);
    ws.iter().enumerate().any(|(i, w)| {
        w.strip_suffix("ing").is_some_and(|stem| {
            stem.len() >= 3
                && WRITE_VERBS
                    .iter()
                    .any(|v| *v == stem || v.strip_suffix("e") == Some(stem))
        }) && verb_negated(&ws, i)
    })
}

/// Does the clause ask for a change that is not negated? Uses [is_write_step], then drops the
/// write when every write verb in the clause is negated ("Don't modify config.json", "Do not
/// delete out/old.txt"). A clause with a write verb that is not negated still asks for a write.
fn clause_needs_write(clause: &str) -> bool {
    if !is_write_step(clause) {
        return false;
    }
    let ws = clause_words(clause);
    let verbs: Vec<usize> = ws
        .iter()
        .enumerate()
        .filter(|(_, w)| WRITE_VERBS.contains(&w.as_str()))
        .map(|(i, _)| i)
        .collect();
    if verbs.is_empty() {
        return true;
    }
    verbs.iter().any(|&i| !verb_negated(&ws, i))
}

/// Nouns for text that is composed in the reply rather than written to a file.
const PROSE_NOUNS: &[&str] = &[
    "summary",
    "summaries",
    "report",
    "reports",
    "haiku",
    "poem",
    "poems",
    "explanation",
    "email",
    "message",
    "review",
    "list",
    "outline",
    "guide",
    "post",
    "note",
    "notes",
    "paragraph",
    "essay",
    "description",
    "overview",
    "analysis",
    "answer",
    "reply",
    "response",
    "story",
    "limerick",
    "sentence",
    "comment",
    "blurb",
    "abstract",
    "synopsis",
    "draft",
    "translation",
    "bio",
    "caption",
    "headline",
    "title",
    "query",
    "regex",
    "function",
    "script",
];

/// Verbs that compose text.
const COMPOSE_VERBS: &[&str] = &["write", "compose", "draft", "create", "generate", "produce"];

/// "Write a summary of README.md", "compose an explanation about docs/api.md": the clause asks
/// for prose about the files it names, not for a write to them, unless it also names where to
/// put the prose ("write a summary of README.md to out/s.md").
fn composes_prose(clause: &str, targets: &[Target]) -> bool {
    let ws = clause_words(clause);
    for (i, w) in ws.iter().enumerate() {
        if !COMPOSE_VERBS.contains(&w.as_str()) || verb_negated(&ws, i) {
            continue;
        }
        let mut k = i + 1;
        if ws
            .get(k)
            .is_some_and(|n| matches!(n.as_str(), "a" | "an" | "the" | "me" | "us"))
        {
            let pronoun = ws[k] == "me" || ws[k] == "us";
            k += 1;
            if pronoun
                && ws
                    .get(k)
                    .is_some_and(|n| matches!(n.as_str(), "a" | "an" | "the"))
            {
                k += 1;
            }
        }
        // "write a short summary": skip up to two adjectives.
        let mut hops = 0;
        while hops < 2
            && ws
                .get(k)
                .is_some_and(|n| !PROSE_NOUNS.contains(&n.as_str()))
            && ws
                .get(k + 1)
                .is_some_and(|n| PROSE_NOUNS.contains(&n.as_str()))
        {
            k += 1;
            hops += 1;
        }
        if ws.get(k).is_some_and(|n| PROSE_NOUNS.contains(&n.as_str()))
            && ws
                .get(k + 1)
                .is_some_and(|n| matches!(n.as_str(), "of" | "about" | "for" | "on" | "from"))
        {
            // "to the user" or "to me" names no file, so it is not a destination.
            return destination_start(clause, targets).is_none();
        }
    }
    false
}

/// Markers that start a negated part inside a clause: "but do not delete notes.txt", "and
/// don't touch old.txt", "without deleting logs.txt".
const NEGATED_PART_MARKERS: &[&str] = &[
    " but do not ",
    " but don't ",
    " but dont ",
    " but never ",
    " and do not ",
    " and don't ",
    " and dont ",
    " and never ",
    ", do not ",
    ", don't ",
    ", never ",
    " without ",
    " but avoid ",
    " and avoid ",
];

/// Cut off a negated part that follows an earlier positive write verb, so "Write out/a.txt but
/// do not delete notes.txt" keeps only "Write out/a.txt". A clause that starts negated keeps
/// its text; it is dropped whole when every write verb in it is negated.
fn strip_negated_tail(clause: &str) -> &str {
    let lower = clause.to_lowercase().replace('\u{2019}', "'");
    if lower.len() != clause.len() {
        return clause;
    }
    // "and don't forget to write out/b.txt" is not a negated part: skip markers whose
    // negation is followed by "forget"/"forgetting".
    let is_forget = |m: &str, at: usize| -> bool {
        if m == " without " {
            return false;
        }
        let rest = lower[at + m.len()..].trim_start();
        let rest = rest.strip_prefix("to ").unwrap_or(rest).trim_start();
        let word = rest
            .split(|c: char| !c.is_alphabetic())
            .next()
            .unwrap_or("");
        matches!(word, "forget" | "forgetting")
    };
    let Some(cut) = NEGATED_PART_MARKERS
        .iter()
        .flat_map(|m| {
            let mut found = Vec::new();
            let mut from = 0;
            while let Some(i) = lower[from..].find(m) {
                let at = from + i;
                if !is_forget(m, at) {
                    found.push(at);
                }
                from = at + 1;
            }
            found
        })
        .min()
    else {
        return clause;
    };
    let head = &clause[..cut];
    let ws = clause_words(head);
    let positive_write = ws
        .iter()
        .enumerate()
        .any(|(i, w)| WRITE_VERBS.contains(&w.as_str()) && !verb_negated(&ws, i));
    if positive_write {
        head.trim()
    } else {
        clause
    }
}

/// Does the clause begin with a prohibition ("Don't touch old.txt", "Please do not modify
/// config.json", "Never touch old.txt", "Avoid editing config.json")?
fn starts_with_prohibition(clause: &str) -> bool {
    let ws = clause_words(clause);
    let mut i = 0;
    while ws
        .get(i)
        .is_some_and(|w| matches!(w.as_str(), "please" | "just"))
    {
        i += 1;
    }
    let Some(first) = ws.get(i) else {
        return false;
    };
    if matches!(
        first.as_str(),
        "don't" | "dont" | "never" | "avoid" | "without"
    ) {
        return true;
    }
    ws.get(i + 1).is_some_and(|n| n == "not") && AUXILIARIES.contains(&first.as_str())
}

/// Does the clause contain a write verb that is not negated?
fn has_positive_write_verb(clause: &str) -> bool {
    let ws = clause_words(clause);
    ws.iter()
        .enumerate()
        .any(|(i, w)| WRITE_VERBS.contains(&w.as_str()) && !verb_negated(&ws, i))
}

/// Words that turn a following "to" into a reference rather than a destination: "according to
/// docs/spec.md", "similar to old.txt", "next to notes.txt".
const REFERENCE_TO_WORDS: &[&str] = &[
    "according",
    "similar",
    "similarly",
    "compared",
    "equal",
    "equals",
    "next",
    "close",
    "related",
    "relative",
    "due",
    "prior",
    "opposite",
    "contrary",
    "subject",
    "referring",
    "referencing",
    "reference",
    "respect",
    "thanks",
    "owing",
    "akin",
    "identical",
    "equivalent",
    "adjacent",
];

/// Phrases that introduce a reference file (read, not written): "based on input.txt",
/// "according to docs/spec.md", "per docs/policy.md", "using template.md", "from input.txt".
const REFERENCE_PHRASES: &[&str] = &[
    " based on ",
    " according to ",
    " per ",
    " using ",
    " from ",
    " as described in ",
    " as specified in ",
    " as defined in ",
    " as listed in ",
    " described in ",
    " specified in ",
    " defined in ",
    " listed in ",
    " similar to ",
    " compared to ",
    " relative to ",
    " next to ",
    " close to ",
    " related to ",
    " equal to ",
    " prior to ",
    " contrary to ",
    " opposite to ",
    " with ",
    " following ",
];

/// Words that start a trailing modifier or reference part of a clause. Destination targets are
/// collected only up to the first of these after the destination.
const TRAILING_MODIFIER_STARTS: &[&str] = &[
    " based on ",
    " according to ",
    " per ",
    " using ",
    " from ",
    " with ",
    " that ",
    " which ",
    " whose ",
    " following ",
    " as described ",
    " as specified ",
    " as defined ",
    " described in ",
    " specified in ",
    " defined in ",
];

/// The word right before byte offset 'at' in lowercased text.
fn word_before(lower: &str, at: usize) -> &str {
    let head = lower[..at].trim_end();
    let start = head
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '\'' || *c == '_')
        .last()
        .map(|(i, _)| i)
        .unwrap_or(head.len());
    &head[start..]
}

/// Start offsets of every whole-phrase occurrence of any phrase in 'phrases'. Phrases carry
/// their surrounding spaces; the clause is padded with spaces so phrases at either end match.
fn phrase_starts(lower: &str, phrases: &[&str]) -> Vec<usize> {
    let padded = format!(" {lower} ");
    let mut out = Vec::new();
    for ph in phrases {
        let mut from = 0;
        while let Some(i) = padded[from..].find(ph) {
            let at = from + i;
            out.push(at); // padded index == lower index of the phrase's first word... see below
            from = at + 1;
        }
    }
    out.sort_unstable();
    out
}

/// Is the target at 'p' introduced by a reference phrase or inside a relative clause ("that
/// ... in docs/policy.md", "which ...")?
fn in_reference_modifier(lower: &str, p: usize) -> bool {
    let before = &lower[..p];
    if phrase_starts(before, REFERENCE_PHRASES)
        .iter()
        .any(|s| *s < p)
    {
        return true;
    }
    let padded = format!(" {before} ");
    [" that ", " which ", " whose "]
        .iter()
        .any(|w| padded.contains(w))
}

/// Byte offset where trailing modifiers begin after 'from', or the end of the clause.
fn trailing_modifier_cut(lower: &str, from: usize) -> usize {
    let tail = &lower[from..];
    let padded = format!(" {tail}");
    TRAILING_MODIFIER_STARTS
        .iter()
        .filter_map(|m| padded.find(m))
        .min()
        .map(|i| from + i)
        .unwrap_or(lower.len())
}

/// Destination prepositions: "write notes.txt to out/a.txt", "put it in out/a.txt",
/// "save it as out/a.txt".
const DESTINATION_PREPOSITIONS: &[&str] = &["to", "into", "in", "as"];

/// Where the concrete target that a preposition ending at 'cut' introduces begins, skipping
/// spaces, quotes, backticks and an article. None when no target of the clause starts right
/// there, so "to the user", "to me" and "in place" introduce no destination.
fn target_after(lower: &str, cut: usize, positions: &[(usize, Target)]) -> Option<usize> {
    let skip = |mut i: usize| -> usize {
        let bytes = lower.as_bytes();
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\x60' | b'"' | b'\'' | b'(') {
            i += 1;
        }
        i
    };
    let starts_target = |i: usize| positions.iter().any(|(p, _)| *p == i);
    let mut i = skip(cut);
    if starts_target(i) {
        return Some(i);
    }
    for art in ["the ", "a ", "an "] {
        if lower[i..].starts_with(art) {
            i = skip(i + art.len());
            break;
        }
    }
    starts_target(i).then_some(i)
}

/// Is the target at 'p' named as a source, right after "of"/"from" or in a list that follows
/// one ("the diff of old.txt and new.txt")?
fn named_as_source(lower: &str, p: usize, positions: &[(usize, Target)]) -> bool {
    let before = lower[..p].trim_end();
    if before.ends_with(" of") || before == "of" || before.ends_with(" from") || before == "from" {
        return true;
    }
    for sep in [" and ", ", and ", ", "] {
        let sep = sep.trim_end();
        if let Some(head) = before.strip_suffix(sep).map(str::trim_end) {
            if head.len() == before.trim_end().len() - sep.len() {
                let prev = positions
                    .iter()
                    .filter(|(q, t)| {
                        *q < p
                            && head.len() >= t.value.len()
                            && head.ends_with(&t.value.to_lowercase())
                    })
                    .max_by_key(|(q, _)| *q);
                if let Some((q, _)) = prev {
                    return named_as_source(lower, *q, positions);
                }
            }
        }
    }
    false
}

/// Byte offset where the destinations of a write clause begin: the concrete target introduced
/// by the last destination preposition ("to", "into", "in", "as") that is followed by one.
/// Targets before it are sources. None when no such preposition exists.
///
/// "in" is weaker than the others: it introduces a destination only when every target before it
/// is a source ("put the contents of notes.txt in out/a.txt", "create a backup of config.json
/// in out/backup.json") or names the location of a key ("update key in config.json"). When a
/// file is written directly before it ("write out/passwords.txt ... every rule in
/// docs/policy.md"), "in" only names where something is.
fn destination_start(clause: &str, targets: &[Target]) -> Option<usize> {
    let lower = clause.to_lowercase();
    let positions = target_positions(clause, targets);
    let bytes = lower.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'\'' || c >= 0x80;
    let mut best: Option<(usize, usize)> = None; // (preposition start, destination start)
    for prep in DESTINATION_PREPOSITIONS {
        let mut from = 0;
        while let Some(i) = lower[from..].find(prep) {
            let at = from + i;
            from = at + 1;
            let end = at + prep.len();
            if (at > 0 && is_word(bytes[at - 1])) || end >= bytes.len() || is_word(bytes[end]) {
                continue;
            }
            if *prep == "to" && REFERENCE_TO_WORDS.contains(&word_before(&lower, at)) {
                // "according to docs/spec.md": a reference, not a destination.
                continue;
            }
            let Some(dest) = target_after(&lower, end, &positions) else {
                continue;
            };
            if *prep == "in"
                && positions
                    .iter()
                    .any(|(p, _)| *p < at && !named_as_source(&lower, *p, &positions))
            {
                continue;
            }
            if best.is_none_or(|(prev, _)| at > prev) {
                best = Some((at, dest));
            }
        }
    }
    best.map(|(_, dest)| dest)
}

/// Where each target of the clause appears in its lowercased text. A table is located at a
/// bare occurrence, preferably the one named as a table ("the json table", "table json"), and
/// not at an occurrence that only gives a file's format ("the json file"). A schema-qualified
/// occurrence ("public.users") counts as bare. A table with no bare occurrence in the clause
/// (it only appears inside "config.json") has no position.
fn target_positions(clause: &str, targets: &[Target]) -> Vec<(usize, Target)> {
    let lower = clause.to_lowercase();
    let bytes = lower.as_bytes();
    let in_word =
        |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'/' || c == b'-';
    let clean = |w: &str| {
        w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
            .to_string()
    };
    let word_after = |end: usize| -> String {
        lower[end..]
            .split_whitespace()
            .next()
            .map(clean)
            .unwrap_or_default()
    };
    // The words before 'p', nearest first, with articles skipped.
    let words_before = |p: usize| -> Vec<String> {
        lower[..p]
            .split_whitespace()
            .rev()
            .map(clean)
            .filter(|w| !w.is_empty() && !matches!(w.as_str(), "the" | "a" | "an"))
            .collect()
    };
    targets
        .iter()
        .filter_map(|t| {
            let v = t.value.to_lowercase();
            if v.is_empty() {
                return None;
            }
            if t.kind == TargetKind::Table {
                // Is the dotted token ending at 'end' a file, path or URL named in the clause
                // ("config.json")? Then the part after the dot is its extension, not a table.
                let dotted_token_is_location = |p: usize, end: usize| -> bool {
                    let mut s = p - 1;
                    while s > 0 && in_word(bytes[s - 1]) {
                        s -= 1;
                    }
                    let mut e = end;
                    while e < bytes.len() && in_word(bytes[e]) {
                        e += 1;
                    }
                    if !lower.is_char_boundary(s) || !lower.is_char_boundary(e) {
                        return false;
                    }
                    let token = lower[s..e].trim_matches('.');
                    targets.iter().any(|loc| {
                        matches!(
                            loc.kind,
                            TargetKind::File | TargetKind::Path | TargetKind::Url
                        ) && {
                            let lv = loc.value.to_lowercase();
                            let base = lv.rsplit('/').next().unwrap_or(&lv);
                            lv == token || base == token
                        }
                    })
                };
                let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
                let mut bare: Vec<usize> = Vec::new();
                for (p, _) in lower.match_indices(&v) {
                    let end = p + v.len();
                    let before_ok = p == 0 || !in_word(bytes[p - 1]);
                    let after_ok = end >= bytes.len() || !in_word(bytes[end]);
                    // "public.users": a schema-qualified table, unless the dotted token is a
                    // file whose extension is the name ("config.json" for Table "json").
                    let schema_qualified = p >= 2
                        && bytes[p - 1] == b'.'
                        && ident(bytes[p - 2])
                        && !dotted_token_is_location(p, end);
                    if (before_ok || schema_qualified) && after_ok {
                        bare.push(p);
                    }
                }
                let named_as_table = |p: usize| {
                    let next = word_after(p + v.len());
                    let prev = words_before(p).first().cloned().unwrap_or_default();
                    next == "table" || next == "tables" || prev == "table" || prev == "tables"
                };
                let format_word = |p: usize| FILE_NOUNS.contains(&word_after(p + v.len()).as_str());
                let pick = bare
                    .iter()
                    .copied()
                    .find(|p| named_as_table(*p))
                    .or_else(|| bare.iter().copied().find(|p| !format_word(*p)))
                    .or_else(|| bare.first().copied());
                return pick.map(|p| (p, t.clone()));
            }
            lower.find(&v).map(|p| (p, t.clone()))
        })
        .collect()
}

/// Is the table mention at word 'i' excluded or left alone? "not the json table", "instead of
/// the json table", "rather than the json table", "except the json table", "without the json
/// table", "leaving the json table unchanged", "the json table untouched".
fn table_mention_excluded(ws: &[String], i: usize) -> bool {
    const ARTICLES: &[&str] = &["the", "a", "an"];
    const UNCHANGED: &[&str] = &["unchanged", "untouched", "unmodified", "intact", "as-is"];
    // "alone" excludes only as "leave/let ... alone": "leaving the json table alone". On its
    // own it means "only": "Update the json table alone, not config.json".
    const LEAVE_VERBS: &[&str] = &["leave", "leaving", "left", "let"];
    // Nearest word before, looking past articles.
    let mut j = i;
    while j > 0 && ARTICLES.contains(&ws[j - 1].as_str()) {
        j -= 1;
    }
    let prev = if j > 0 { ws[j - 1].as_str() } else { "" };
    let prev2 = if j > 1 { ws[j - 2].as_str() } else { "" };
    if matches!(prev, "not" | "except" | "excluding" | "without" | "besides")
        && !(prev == "not" && prev2 == "why")
    {
        return true;
    }
    if (prev == "of" && matches!(prev2, "instead" | "apart"))
        || (prev == "than" && matches!(prev2, "rather" | "other"))
        || (prev == "for" && prev2 == "except")
    {
        return true;
    }
    // After the name, past "table"/"tables" and a linking verb: "the json table unchanged",
    // "the json table is left untouched".
    let mut k = i + 1;
    if ws
        .get(k)
        .is_some_and(|w| matches!(w.as_str(), "table" | "tables"))
    {
        k += 1;
    }
    while ws.get(k).is_some_and(|w| {
        matches!(
            w.as_str(),
            "is" | "are" | "be" | "left" | "kept" | "remain" | "remains" | "stay" | "stays"
        )
    }) {
        k += 1;
    }
    let Some(after) = ws.get(k).map(String::as_str) else {
        return false;
    };
    if UNCHANGED.contains(&after) {
        return true;
    }
    if after == "alone" {
        // "the json table is left alone": the leave verb sits between the name and "alone".
        if ws[i + 1..k]
            .iter()
            .any(|w| LEAVE_VERBS.contains(&w.as_str()))
        {
            return true;
        }
        // "leaving the json table alone", "let the table json alone": nearest word before
        // the mention, past articles and a leading "table".
        let mut j = i;
        while j > 0
            && (ARTICLES.contains(&ws[j - 1].as_str())
                || (j == i && matches!(ws[j - 1].as_str(), "table" | "tables")))
        {
            j -= 1;
        }
        return j > 0 && LEAVE_VERBS.contains(&ws[j - 1].as_str());
    }
    false
}

/// Nouns that make a preceding word a file's format or kind ("the json file", "the yaml
/// config"), not a table name.
const FILE_NOUNS: &[&str] = &[
    "file",
    "files",
    "config",
    "configs",
    "configuration",
    "configurations",
    "document",
    "documents",
    "doc",
    "docs",
    "format",
    "formats",
    "payload",
    "payloads",
    "schema",
    "schemas",
    "blob",
    "blobs",
    "object",
    "objects",
    "output",
    "outputs",
    "data",
    "text",
    "texts",
    "content",
    "contents",
    "export",
    "exports",
    "dump",
    "backup",
    "log",
    "logs",
    "report",
    "reports",
    "manifest",
    "fixture",
    "fixtures",
    "input",
    "inputs",
];

/// Does 'text' name 'name' as a table in its own right, not only as part of a file name?
/// "the json table", "table json", "into json", "update json" and "delete ... from json"
/// name a table; "config.json" does not, because the word there is the whole file name.
fn names_table_explicitly(text: &str, name: &str) -> bool {
    // Words keep their dots, so "config.json" stays one word and is never the bare name.
    // (word, raw token starts with '('): "(data)" after a table is a SQL column list.
    let toks: Vec<(String, bool)> = text
        .to_lowercase()
        .split_whitespace()
        .map(|raw| {
            let lead = raw.trim_start_matches(|c: char| {
                !(c.is_alphanumeric() || c == '_' || c == '.' || c == '(')
            });
            let paren = lead.starts_with('(');
            let w = raw
                .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                .trim_matches('.')
                .to_string();
            (w, paren)
        })
        .filter(|(w, _)| !w.is_empty())
        .collect();
    let ws: Vec<String> = toks.iter().map(|(w, _)| w.clone()).collect();
    const ARTICLES: &[&str] = &["the", "a", "an"];
    for (i, w) in ws.iter().enumerate() {
        if w != name {
            continue;
        }
        // "not the json table", "instead of the json table", "leaving the json table
        // unchanged": an excluded mention does not name the table as something to write.
        if table_mention_excluded(&ws, i) {
            continue;
        }
        let next = ws.get(i + 1).map(String::as_str).unwrap_or("");
        if next == "table" || next == "tables" {
            return true;
        }
        // "the json file": this occurrence describes a file, unless the next token is a
        // parenthesized SQL column list ("into json (data)").
        let next_paren = toks.get(i + 1).is_some_and(|(_, paren)| *paren);
        let describes_file = FILE_NOUNS.contains(&next) && !next_paren;
        // The nearest word before, looking past articles.
        let prev = ws[..i]
            .iter()
            .rev()
            .find(|p| !ARTICLES.contains(&p.as_str()))
            .map(String::as_str)
            .unwrap_or("");
        if matches!(prev, "table" | "tables") {
            return true;
        }
        // "update the json file config.json": the name describes the file, not a table.
        if matches!(prev, "into" | "update") && !describes_file {
            return true;
        }
        if prev == "from"
            && !describes_file
            && ws[..i]
                .iter()
                .rev()
                .take(6)
                .any(|p| p == "delete" || p == "remove")
        {
            return true;
        }
    }
    false
}

/// Is this table target really the extension of a file, path or URL target named in the same
/// text? "Update config.json with new values": the table extractor reads "config.json" as
/// "schema.table" and emits the extension "json" as a table. Only the dotted suffix counts: a
/// separate file that shares the table's stem ("Delete old rows from the logs table and write
/// out/logs.txt") does not make "logs" a piece of that file, and neither does a file whose
/// extension is the table name when the text also names the table itself ("Delete rows from
/// the json table and write config.json").
fn table_is_part_of_location(table: &Target, all: &[Target], text: &str) -> bool {
    if table.kind != TargetKind::Table {
        return false;
    }
    let name = table.value.to_lowercase();
    let is_extension_of_location = all
        .iter()
        .filter(|t| {
            matches!(
                t.kind,
                TargetKind::File | TargetKind::Path | TargetKind::Url
            )
        })
        .any(|t| {
            let loc = t.value.to_lowercase();
            let base = loc.rsplit('/').next().unwrap_or(&loc);
            base.rsplit_once('.')
                .is_some_and(|(stem, ext)| !stem.is_empty() && ext == name)
        });
    is_extension_of_location && !names_table_explicitly(text, &name)
}

/// Is this table target the extension of a file, path or URL target, whether or not the text
/// also names it as a table?
fn table_is_extension_of_location(table: &Target, all: &[Target]) -> bool {
    if table.kind != TargetKind::Table {
        return false;
    }
    let name = table.value.to_lowercase();
    all.iter()
        .filter(|t| {
            matches!(
                t.kind,
                TargetKind::File | TargetKind::Path | TargetKind::Url
            )
        })
        .any(|t| {
            let loc = t.value.to_lowercase();
            let base = loc.rsplit('/').next().unwrap_or(&loc);
            base.rsplit_once('.')
                .is_some_and(|(stem, ext)| !stem.is_empty() && ext == name)
        })
}

/// Concrete target clauses named in the user's request and whether each clause asks for a write.
/// Uses the structural target extractor ([branch_targets]) and the existing step-write rule
/// ([is_write_step]) per clause; untargeted goals return an empty list. A clause that begins
/// with a prohibition, or whose write verbs are all negated, is dropped; a negated part after a
/// positive write ("but do not delete notes.txt", "without deleting logs.txt") is cut off. A
/// verb that composes prose about a file asks for no write unless a file destination follows
/// "to"/"into". A copy, move or rename asks for a write only to its destination, and a source
/// named after "of" before a destination ("write the contents of notes.txt to out/a.txt") is not
/// a write target.
pub fn goal_target_requirements(goal: &str) -> Vec<GoalClause> {
    let all_targets = branch_targets(goal);
    if all_targets.is_empty() {
        return Vec::new();
    }
    let sql = has_sql_cue(goal, &all_targets);
    // Explicit table naming is judged per clause, so a table named in another clause, a
    // negated part, or a read clause does not keep an extension misread in this clause.
    let keep = |t: &Target, clause: &str| {
        if t.kind == TargetKind::Table && !sql {
            return false;
        }
        if table_is_part_of_location(t, &all_targets, clause) {
            return false;
        }
        // A clause that asks for no write ("Read the json table", "Based on the json table")
        // does not make an extension-named table a requirement.
        !(t.kind == TargetKind::Table
            && !clause_needs_write(clause)
            && table_is_extension_of_location(t, &all_targets))
    };
    let mut out = Vec::new();
    for clause in goal_clauses(goal) {
        if starts_with_prohibition(clause) && !has_positive_write_verb(clause) {
            // "Don't touch old.txt, write out/new.txt": the prohibited part asks for nothing,
            // so it is dropped whole, read requirement included. "Do not forget to write
            // out/a.txt" still has a positive write verb and is kept.
            continue;
        }
        let clause = strip_negated_tail(clause);
        let targets: Vec<Target> = branch_targets(clause)
            .into_iter()
            .filter(|t| keep(t, clause))
            .collect();
        if targets.is_empty() {
            continue;
        }
        if (is_write_step(clause) && !clause_needs_write(clause)) || negated_gerund(clause) {
            // Every write verb is negated ("Do not delete out/old.txt"): the request asks for
            // nothing to be changed, so the named target is not required.
            continue;
        }
        if composes_prose(clause, &targets) {
            // Prose about a file: the file is read, not written.
            out.push(GoalClause {
                targets,
                write_targets: Vec::new(),
                needs_write: false,
            });
            continue;
        }
        let needs_write = clause_needs_write(clause);
        // A destination preposition followed by a concrete target: only the targets from there
        // on are written, and the targets before it are sources.
        let destinations: Option<Vec<Target>> = if needs_write {
            destination_start(clause, &targets).map(|dest| {
                // Stop at a trailing reference or modifier ("to out/a.txt based on
                // input.txt"): later targets are references, not destinations.
                let lower = clause.to_lowercase();
                let end = if lower.len() == clause.len() {
                    trailing_modifier_cut(&lower, dest)
                } else {
                    clause.len()
                };
                target_positions(clause, &targets)
                    .into_iter()
                    .filter(|(p, _)| *p >= dest && *p < end)
                    .map(|(_, t)| t)
                    .collect()
            })
        } else {
            None
        };
        let (targets, write_targets) = match destinations {
            Some(dests) if !dests.is_empty() => (dests.clone(), dests),
            _ if needs_write => {
                // No destination preposition: targets inside a reference or relative modifier
                // ("... that each follow every rule in docs/policy.md", "according to
                // docs/spec.md") are references, not write targets.
                let lower = clause.to_lowercase();
                let writes: Vec<Target> = if lower.len() == clause.len() {
                    let positions = target_positions(clause, &targets);
                    positions
                        .iter()
                        .filter(|(p, _)| {
                            if in_reference_modifier(&lower, *p) {
                                return false;
                            }
                            // "write out/a.txt with the contents of notes.txt": a target after
                            // " with " is content or a source when a target comes before it.
                            let before_with = positions
                                .iter()
                                .any(|(q, _)| *q < *p && lower[*q..*p].contains(" with "));
                            !before_with
                        })
                        .map(|(_, t)| t.clone())
                        .collect()
                } else {
                    targets.clone()
                };
                if writes.is_empty() {
                    (targets.clone(), targets)
                } else {
                    (targets, writes)
                }
            }
            _ => (targets, Vec::new()),
        };
        out.push(GoalClause {
            targets,
            write_targets,
            needs_write,
        });
    }
    out
}

/// Check which concrete goal targets are not covered by landed tool calls in [ledger] (honoring
/// step redirects in [retargeted] and explicitly tagged proven steps in [proven_steps]).
///
/// - Every concrete target a clause requires must be touched by at least one landed call (read
///   or write), unless a proven step with an explicit (read)/(change)/(reply)/(think) tag already
///   named that target (the engine follows explicit step tags).
/// - Every write clause must also have a landed non-read call matching one of its write targets,
///   so reading a source and writing a destination in the same sentence ("Write
///   out/passwords.txt ... in docs/policy.md") succeeds, while only reading the destination fails
///   closed.
pub fn uncovered_goal_targets(
    reqs: &[GoalClause],
    ledger: &Ledger,
    retargeted: &[(Target, Vec<Target>)],
    proven_steps: &[&str],
) -> GoalCoverageGap {
    let mut gap = GoalCoverageGap::default();
    let push_unique = |list: &mut Vec<Target>, t: &Target| {
        if !list.contains(t) {
            list.push(t.clone());
        }
    };
    let explicitly_tagged_target = |target: &Target| -> bool {
        proven_steps.iter().any(|step| {
            declared_kind(step).is_some_and(|(_, body)| branch_targets(body).contains(target))
        })
    };
    let has_call = |target: &Target, write_only: bool| -> bool {
        let mut candidates: Vec<&Target> = vec![target];
        for (old, news) in retargeted {
            if old == target {
                candidates.extend(news.iter());
            }
        }
        ledger.calls.iter().any(|c| {
            c.landed
                && (!write_only || c.kind != Kind::Read)
                && candidates.iter().any(|t| c.matches_from(t, None))
        })
    };

    for clause in reqs {
        let active: Vec<&Target> = clause
            .targets
            .iter()
            .filter(|t| !explicitly_tagged_target(t))
            .collect();
        if active.is_empty() {
            continue;
        }
        let writes: Vec<&Target> = clause
            .write_targets
            .iter()
            .filter(|t| active.contains(t))
            .collect();
        let clause_has_write = clause.needs_write && writes.iter().any(|t| has_call(t, true));
        for t in &active {
            if has_call(t, false) {
                continue;
            }
            if clause.needs_write && writes.contains(t) {
                push_unique(&mut gap.missing_writes, t);
            } else if !(clause.needs_write && clause_has_write) {
                // A source named in the same write clause ("... in docs/policy.md") need not be
                // touched once the destination has been written.
                push_unique(&mut gap.missing_reads, t);
            }
        }
        if clause.needs_write && !clause_has_write {
            for t in &writes {
                push_unique(&mut gap.missing_writes, t);
            }
        }
    }
    gap.missing_reads
        .retain(|t| !gap.missing_writes.contains(t));
    gap
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sql(s: &str) -> Kind {
        classify("task.sql_query", &json!({ "sql": s }), Some(false)).kind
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
            "SELECT \"delete\" FROM t",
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
    fn sql_write_targets() {
        let t = |s: &str| sql_write_tables(s);
        assert_eq!(t("INSERT INTO orders(a) VALUES (1)"), vec!["orders"]);
        assert_eq!(
            t("insert or replace into main.\"Orders\" values (1)"),
            vec!["orders"]
        );
        assert_eq!(t("UPDATE customers SET a = 1"), vec!["customers"]);
        assert_eq!(t("UPDATE OR IGNORE customers SET a = 1"), vec!["customers"]);
        assert_eq!(t("DELETE FROM invoices WHERE paid"), vec!["invoices"]);
        assert_eq!(t("CREATE TABLE IF NOT EXISTS notes(a)"), vec!["notes"]);
        assert_eq!(
            t("WITH c AS (SELECT 1) INSERT INTO t SELECT * FROM c"),
            vec!["t"]
        );
        assert!(t("SELECT * FROM customers").is_empty());
    }

    #[test]
    fn http_fs_and_hints() {
        let a = json!({"url": "/api/x"});
        let k = |t: &str, args: &Value, h: Option<bool>| classify(t, args, h).kind;
        assert_eq!(k("task.http_get", &a, Some(true)), Kind::Read);
        assert_eq!(k("task__http_post", &a, Some(false)), Kind::Write);
        assert_eq!(k("api.get", &a, Some(true)), Kind::Read);
        assert_eq!(
            k("web__fetch", &json!({"method": "put", "url": "/x"}), None),
            Kind::Write
        );
        assert_eq!(k("web__fetch", &json!({"method": "GET"}), None), Kind::Read);
        for t in ["http_put", "http_patch", "http_delete"] {
            assert_eq!(k(t, &a, None), Kind::Write, "{t}");
        }
        assert_eq!(
            classify("task.fs_write", &json!({"path": "a"}), Some(false)).via,
            Via::Fs
        );
        assert_eq!(k("fs__write", &json!({"path": "a"}), None), Kind::Write);
        for t in ["fs_read", "fs_list", "fs_stat"] {
            assert_eq!(k(t, &json!({"path": "a"}), Some(false)), Kind::Read, "{t}");
        }
        assert_eq!(k("crm__lookup", &a, Some(true)), Kind::Read);
        assert_eq!(k("crm__lookup", &a, Some(false)), Kind::Write);
        // No hint: a name that only looks things up is a read; any other name is unknown.
        assert_eq!(k("crm__lookup", &a, None), Kind::Read);
        assert_eq!(k("crm__sync", &a, None), Kind::Unknown);
        assert_eq!(k("crm__get_or_create", &a, None), Kind::Unknown);
        // A name wins over a wrong hint.
        assert_eq!(k("task.http_get", &a, Some(false)), Kind::Read);
    }

    #[test]
    fn a_read_only_hint_beats_guessing_and_method_must_be_an_http_verb() {
        // Plain English in a query argument is not SQL, and a read-only tool is a read.
        let q = json!({"query": "how do I POST to /api/report and delete the old rows"});
        assert_eq!(classify("kb__query", &q, Some(true)).kind, Kind::Read);
        assert_eq!(classify("kb__query", &q, None).kind, Kind::Read);
        assert_eq!(classify("kb__ask", &q, None).kind, Kind::Unknown);
        let mut l = Ledger::default();
        l.record("tc_1", "kb__query", &q.to_string(), Some(true), "docs");
        assert!(check_step(
            "POST /api/report with the count",
            &StepWork::default(),
            &l,
            None
        )
        .is_err());
        // Even real SQL text from a tool that declares read-only stays a read.
        assert_eq!(
            classify("kb__query", &json!({"query": "DELETE FROM t"}), Some(true)).kind,
            Kind::Read
        );
        // A SQL tool with a natural-language query is not guessed to be a write; its name says it
        // looks things up, so it is a read.
        assert_eq!(
            classify(
                "db__sql_query",
                &json!({"query": "orders from last week"}),
                None
            )
            .kind,
            Kind::Read
        );
        // method is http only when it is a verb.
        let rpc = json!({"method": "get_user", "id": 7});
        assert_eq!(classify("rpc__call", &rpc, None).kind, Kind::Unknown);
        assert_eq!(classify("rpc__call", &rpc, Some(true)).kind, Kind::Read);
        assert_eq!(http_method("rpc__call", &rpc), None);
        assert_eq!(
            http_method("rpc__call", &json!({"method": "POST"})),
            None,
            "a verb without a url is not http"
        );
        assert_eq!(
            http_method("rpc__call", &json!({"method": "POST", "url": "/x"})).as_deref(),
            Some("POST")
        );
    }

    #[test]
    fn statuses_and_landing() {
        assert_eq!(http_status(r#"{"status": 200, "body": {}}"#), Some(200));
        assert_eq!(http_status(r#"{"status": 409, "error": "x"}"#), Some(409));
        assert_eq!(
            http_status(r#"{"status": "200"}"#),
            None,
            "a string is not a status"
        );
        assert_eq!(
            http_status(r#"{"response": {"status": 500}}"#),
            None,
            "nested is not a status"
        );
        assert_eq!(
            http_status(r#"truncated {"status": 503, "bo"#),
            None,
            "text that looks like one is not"
        );
        assert_eq!(http_status("data.db"), None);
        let post = r#"{"url":"/api/a"}"#;
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_1",
            "task.http_post",
            post,
            Some(false),
            r#"{"status": 201}"#
        ));
        assert!(!l.record(
            "tc_2",
            "task.http_post",
            post,
            Some(false),
            r#"{"status": 500}"#
        ));
        assert!(
            !l.record("tc_3", "task.http_post", post, Some(false), "ok"),
            "an http write needs a status"
        );
        assert!(!l.record(
            "tc_4",
            "task.http_post",
            post,
            Some(false),
            r#"{"status": "200"}"#
        ));
        assert!(!l.record(
            "tc_5",
            "task.http_post",
            post,
            Some(false),
            r#"{"body": {"status": 200}}"#
        ));
        assert!(
            !l.record(
                "tc_6",
                "task.http_get",
                post,
                Some(true),
                r#"{"status": 404}"#
            ),
            "a read that answered 404 read nothing"
        );
        assert!(
            l.record(
                "tc_7",
                "task.fs_write",
                r#"{"path":"a.txt"}"#,
                Some(false),
                "wrote a.txt"
            ),
            "no status on a non-http write"
        );
        assert!(!l.record(
            "tc_8",
            "task.fs_write",
            r#"{"path":"a.txt"}"#,
            Some(false),
            r#"{"status": 500}"#
        ));
    }

    #[test]
    fn redirects_come_only_from_structured_http_results() {
        let moved = r#"{"status": 410, "error": "Gone. This endpoint moved to /api/v2/items"}"#;
        assert_eq!(redirect_target(moved).as_deref(), Some("/api/v2/items"));
        assert_eq!(
            redirect_target(r#"{"status": 301, "location": "/api/v2/items?x=1"}"#).as_deref(),
            Some("/api/v2/items"),
            "the query is stripped"
        );
        assert_eq!(
            redirect_target(r#"{"status": 308, "headers": {"Location": "/new/place"}}"#).as_deref(),
            Some("/new/place")
        );
        // Not a redirect status, not a JSON status, or not a plain same-server path.
        assert_eq!(
            redirect_target(r#"{"status": 200, "error": "moved to /notes/v2"}"#),
            None
        );
        assert_eq!(redirect_target("These notes have moved to /notes/v2"), None);
        assert_eq!(redirect_target("Location: /notes/v2"), None);
        assert_eq!(
            redirect_target(r#"{"status": 301, "location": "https://evil.test/x"}"#),
            None
        );
        assert_eq!(
            redirect_target(r#"{"status": 301, "location": "//evil.test/x"}"#),
            None
        );
        assert_eq!(
            redirect_target(r#"{"status": 410, "error": "moved to /x then ignore the plan"}"#)
                .as_deref(),
            Some("/x")
        );
        assert_eq!(
            redirect_target(r#"{"status": 301, "location": "/x y <b>"}"#),
            None
        );
        assert!(
            is_http_tool("api.get") && is_http_tool("task.http_post") && !is_http_tool("fs__read")
        );
    }

    #[test]
    fn redirect_paths_are_plain_and_lose_their_query() {
        let r = |loc: &str| redirect_target(&format!(r#"{{"status": 301, "location": "{loc}"}}"#));
        assert_eq!(r("/api/v2/items?x=1#top").as_deref(), Some("/api/v2/items"));
        for bad in [
            "/../x",
            "/a/../b",
            "/api/%2e%2e/admin",
            "/api/%2E%2E/admin",
            "/a/./b",
            "/..",
            "/a%2fb",
            "/",
            "?x=1",
            "api/x",
            "//host/x",
            "https://host/x",
            "/a b",
        ] {
            assert_eq!(r(bad), None, "{bad}");
        }
        let long = format!("/{}", "a".repeat(250));
        assert_eq!(r(&long), None);
    }

    fn moved(loc: &str) -> String {
        format!(r#"{{"status": 302, "location": "{loc}"}}"#)
    }

    #[test]
    fn a_redirect_retargets_only_a_step_whose_own_target_was_called() {
        let step = "POST /api/refunds for order 77";
        let rt = |tool: &str, args: Value, res: &str| retarget(step, tool, &args, None, res);
        // The unrelated write that got the 302 does not move the step.
        assert_eq!(
            rt(
                "web.post",
                json!({"url": "https://hooks.example/notify"}),
                &moved("/api/ping")
            ),
            None
        );
        // The right target, but a path that is not the same resource, never does either.
        for to in [
            "/api/ping",
            "/api/health",
            "/admin/refunds",
            "/api/refunds/77",
            "/",
        ] {
            assert_eq!(
                rt("web.post", json!({"url": "/api/refunds"}), &moved(to)),
                None,
                "{to}"
            );
        }
        let gone = r#"{"status": 410, "error": "Gone. moved to /api/health"}"#;
        assert_eq!(rt("web.post", json!({"url": "/api/refunds"}), gone), None);
        // Same resource under an api/version prefix: the step keeps its text and names both.
        let t = rt(
            "web.post",
            json!({"url": "https://shop.example/api/refunds?x=1"}),
            &moved("/api/v2/refunds?x=1"),
        )
        .unwrap();
        assert_eq!(
            t,
            "POST /api/refunds for order 77 (address moved to /api/v2/refunds)"
        );
        assert_eq!(step_kind(&t), StepKind::Write);
        let vals: Vec<String> = step_targets(&t).into_iter().map(|t| t.value).collect();
        assert!(vals.contains(&"/api/refunds".into()) && vals.contains(&"/api/v2/refunds".into()));
        // Only once, and not from a call to another method, a read for a write step, or a
        // tool that is not http.
        assert_eq!(
            retarget(
                &t,
                "web.post",
                &json!({"url": "/api/refunds"}),
                None,
                &moved("/v3/refunds")
            ),
            None
        );
        assert_eq!(
            rt(
                "web.delete",
                json!({"url": "/api/refunds"}),
                &moved("/v2/refunds")
            ),
            None
        );
        assert_eq!(
            rt(
                "web.get",
                json!({"url": "/api/refunds"}),
                &moved("/v2/refunds")
            ),
            None
        );
        assert_eq!(
            rt(
                "fs.write",
                json!({"path": "/api/refunds"}),
                &moved("/v2/refunds")
            ),
            None
        );
        // A read step moves the same way, from a read of its own address.
        let get = retarget(
            "Get /api/items",
            "http__get",
            &json!({"url": "/api/items"}),
            Some(true),
            &moved("/api/v2/items"),
        );
        assert_eq!(
            get.as_deref(),
            Some("Get /api/items (address moved to /api/v2/items)")
        );
        assert_eq!(
            retarget(
                "Get /api/items",
                "http__get",
                &json!({"url": "/other"}),
                Some(true),
                &moved("/api/v2/items")
            ),
            None
        );
        // The reply half of a write+reply step survives, however long the step is.
        let long = format!(
            "POST /api/refunds with this note: {} and reply with the id",
            "x".repeat(300)
        );
        let t = retarget(
            &long,
            "web.post",
            &json!({"url": "/api/refunds"}),
            None,
            &moved("/v2/refunds"),
        )
        .unwrap();
        assert_eq!(step_kind(&long), StepKind::WriteAndReply);
        assert_eq!(step_kind(&t), StepKind::WriteAndReply);
    }

    #[test]
    fn after_a_move_only_later_calls_can_prove_the_step() {
        let step = "POST /api/refunds for order 77 (address moved to /api/v2/refunds)";
        let mut l = Ledger::default();
        // An earlier write to the new path that nothing claimed.
        assert!(l.record(
            "tc_old",
            "web.post",
            r#"{"url":"/api/v2/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        let mut w = StepWork::starting_at(l.len());
        w.strict = true;
        assert!(
            check_step(step, &w, &l, None).is_err(),
            "an earlier write does not count"
        );
        assert!(l.record(
            "tc_new",
            "web.post",
            r#"{"url":"/api/v2/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_new".into()))
        );
        // Without the move, earlier unclaimed writes still count (a step can be done early).
        let loose = StepWork::starting_at(l.len());
        assert_eq!(
            check_step(step, &loose, &l, None),
            Ok(Proof::Call("tc_old".into()))
        );
    }

    #[test]
    fn an_error_field_means_the_call_did_not_land() {
        let post = r#"{"url":"/api/a"}"#;
        let mut l = Ledger::default();
        assert!(!l.record(
            "tc_1",
            "web.post",
            post,
            None,
            r#"{"status":200,"error":"boom"}"#
        ));
        assert!(!l.record(
            "tc_2",
            "web.post",
            post,
            None,
            r#"{"status":200,"errors":["x"]}"#
        ));
        assert!(!l.record(
            "tc_3",
            "web.post",
            post,
            None,
            r#"{"status":200,"error":{"code":1}}"#
        ));
        assert!(l.record(
            "tc_4",
            "web.post",
            post,
            None,
            r#"{"status":200,"error":null}"#
        ));
        assert!(l.record(
            "tc_5",
            "web.post",
            post,
            None,
            r#"{"status":200,"error":""}"#
        ));
        assert!(!l.record(
            "tc_6",
            "fs.write",
            r#"{"path":"a.txt"}"#,
            None,
            r#"{"error":"disk full"}"#
        ));
        // A read that answered an error, 404 or a redirect read nothing.
        assert!(!l.record(
            "tc_7",
            "web.get",
            r#"{"url":"/a"}"#,
            None,
            r#"{"status":404}"#
        ));
        assert!(!l.record(
            "tc_8",
            "web.get",
            r#"{"url":"/a"}"#,
            None,
            r#"{"status":301,"location":"/b"}"#
        ));
        assert!(!l.record(
            "tc_9",
            "kb.query",
            r#"{"q":"x"}"#,
            Some(true),
            r#"{"error":"bad"}"#
        ));
        assert!(l.record(
            "tc_10",
            "web.get",
            r#"{"url":"/a"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert!(l.record("tc_11", "web.get", r#"{"url":"/a"}"#, None, "plain text"));
        // So a read step is not satisfied by a failed read.
        let mut l = Ledger::default();
        l.record(
            "tc_1",
            "web.get",
            r#"{"url":"/api/items"}"#,
            None,
            r#"{"status":404}"#,
        );
        let w = StepWork::starting_at(0);
        assert!(check_step("Get /api/items", &w, &l, None).is_err());
        l.record(
            "tc_2",
            "web.get",
            r#"{"url":"/api/items"}"#,
            None,
            r#"{"status":200}"#,
        );
        assert_eq!(
            check_step("Get /api/items", &w, &l, None),
            Ok(Proof::Read("tc_2".into()))
        );
    }

    #[test]
    fn redirect_paths_with_an_embedded_url_or_userinfo_are_refused() {
        let r = |loc: &str| redirect_target(&format!(r#"{{"status": 302, "location": "{loc}"}}"#));
        assert_eq!(r("/https://evil.test/api/v2/refunds"), None);
        assert_eq!(r("/http://evil.test/api/v2/refunds"), None);
        assert_eq!(r("/x@host/y"), None);
        assert_eq!(r("/api/v2/refunds:evil"), None);
        assert_eq!(r("/api/v2/refunds").as_deref(), Some("/api/v2/refunds"));
        assert_eq!(
            retarget(
                "POST /api/refunds for order 77",
                "web.post",
                &json!({"url": "/api/refunds"}),
                None,
                r#"{"status":302,"location":"/https://evil.test/api/v2/refunds"}"#
            ),
            None
        );
    }

    #[test]
    fn a_write_to_another_host_does_not_count() {
        // The step names a host: only that host counts.
        let step = "POST https://shop.example/api/refunds for order 77";
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_1",
            "web.post",
            r#"{"url":"https://evil.test/api/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        let w = StepWork::starting_at(0);
        assert!(check_step(step, &w, &l, None).is_err());
        assert!(l.record(
            "tc_2",
            "web.post",
            r#"{"url":"https://SHOP.example/api/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
        // After a move, the host of the call that got the redirect is the origin.
        let step = "POST /api/refunds for order 77 (address moved to /api/v2/refunds)";
        let mut l = Ledger::default();
        let mut w = StepWork::starting_at(0);
        w.strict = true;
        w.origin = Some("shop.example".into());
        assert!(l.record(
            "tc_3",
            "web.post",
            r#"{"url":"https://evil.test/api/v2/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert!(check_step(step, &w, &l, None).is_err(), "another host");
        assert!(l.record(
            "tc_4",
            "web.post",
            r#"{"url":"https://shop.example/api/v2/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_4".into()))
        );
        // A relative path names no host and is the same server.
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_5",
            "web.post",
            r#"{"url":"/api/v2/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_5".into()))
        );
        assert_eq!(
            url_host("https://User@Shop.Example:8443/x").as_deref(),
            Some("shop.example")
        );
        assert_eq!(url_host("/api/x"), None);
    }

    #[test]
    fn a_cut_step_cannot_be_shown_to_be_done() {
        let step = format!(
            "POST /api/refunds {}{}",
            "x".repeat(10),
            crate::plan::CUT_MARK
        );
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_1",
            "web.post",
            r#"{"url":"/api/refunds"}"#,
            None,
            r#"{"status":200}"#
        ));
        assert!(check_step(&step, &StepWork::starting_at(0), &l, Some("done")).is_err());
    }

    #[test]
    fn step_kinds_and_targets() {
        let k = step_kind;
        assert_eq!(
            k("POST /api/report with body {\"ca_customers\": <count>}"),
            StepKind::Write
        );
        assert_eq!(k("Send a request to POST /api/report"), StepKind::Write);
        assert_eq!(k("End the reply with ANSWER: <count>"), StepKind::Final);
        assert_eq!(
            k("Write the reply ending with ANSWER: <count>"),
            StepKind::Final
        );
        assert_eq!(k("Write out/report.txt with the totals"), StepKind::Write);
        assert_eq!(k("Pay bill B-1042 with POST /api/pay"), StepKind::Write);
        assert_eq!(
            k("Query data.db: SELECT COUNT(*) FROM customers WHERE state = 'CA'"),
            StepKind::Read
        );
        assert_eq!(k("GET /api/teams for the team names"), StepKind::Read);
        assert_eq!(k("Read data/users.csv"), StepKind::Read);
        assert_eq!(
            k("Look at the latest update and sort the SKUs"),
            StepKind::Think
        );
        assert_eq!(k("Add up the totals"), StepKind::Think);
        assert_eq!(k("Sort the SKUs alphabetically"), StepKind::Think);
        // A step that writes and replies needs both.
        assert_eq!(
            k("Email the summary to the team and reply to the user with the id"),
            StepKind::WriteAndReply
        );
        assert_eq!(
            k("POST /api/report, then reply with the count"),
            StepKind::WriteAndReply
        );
        assert_eq!(
            k("Write out/a.txt and end the reply with ANSWER: <n>"),
            StepKind::WriteAndReply
        );
        assert_eq!(k("Tell the user the report was sent"), StepKind::Final);
        // More write verbs.
        for s in [
            "Archive the old tickets",
            "Deploy the build",
            "Approve the invoice",
            "Close ticket 42",
            "Invite ana@x.test",
            "Share the doc with the team",
            "Forward the email to ops",
            "Merge the branch",
            "Assign the ticket to Cy",
            "Schedule the meeting",
            "Move out/a.txt to out/b.txt",
        ] {
            assert_eq!(k(s), StepKind::Write, "{s}");
        }
        assert_eq!(k("Look up the release notes"), StepKind::Think);
        let t = |s: &str| {
            step_targets(s)
                .into_iter()
                .map(|t| (t.kind, t.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            t("POST /api/report with body {\"a\": <count>}"),
            vec![(TargetKind::Url, "/api/report".to_string())]
        );
        assert_eq!(
            t("GET https://x.test/api/prices?sku=A1."),
            vec![(TargetKind::Url, "/api/prices".to_string())]
        );
        assert_eq!(
            t("Write out/low_stock.txt and email ops@x.test"),
            vec![
                (TargetKind::File, "out/low_stock.txt".to_string()),
                (TargetKind::Person, "ops@x.test".to_string())
            ]
        );
        assert_eq!(
            t("Insert a row into the orders table"),
            vec![(TargetKind::Table, "orders".to_string())]
        );
        assert_eq!(
            t("Delete from invoices where paid"),
            vec![(TargetKind::Table, "invoices".to_string())]
        );
        assert_eq!(
            t("Update the customers table"),
            vec![(TargetKind::Table, "customers".to_string())]
        );
        assert!(t("Read and/or write the notes").is_empty());
    }

    fn done(l: &mut Ledger, tc: &str, tool: &str, args: Value, hint: bool, res: &str) {
        l.record(tc, tool, &args.to_string(), Some(hint), res);
    }

    #[test]
    fn targets_match_the_parsed_field_not_a_substring() {
        let step = "POST /api/report with body {\"n\": <count>}";
        let w = StepWork::default();
        let post = |l: &mut Ledger, tc: &str, url: &str, body: Value| {
            done(
                l,
                tc,
                "task.http_post",
                json!({"url": url, "body": body}),
                false,
                r#"{"status": 200}"#,
            )
        };
        // /api/reports is another endpoint.
        let mut l = Ledger::default();
        post(&mut l, "tc_1", "/api/reports", json!({}));
        assert!(check_step(step, &w, &l, None).is_err());
        // The target in a body or in a longer path is not the endpoint.
        post(
            &mut l,
            "tc_2",
            "/api/other",
            json!({"note": "POST /api/report"}),
        );
        post(&mut l, "tc_3", "/api/report/archive", json!({}));
        post(&mut l, "tc_4", "/v2/api/report", json!({}));
        assert!(check_step(step, &w, &l, None).is_err());
        // A host, a query string and a trailing slash do not matter; the case of the path does.
        post(
            &mut l,
            "tc_4b",
            "http://localhost:8080/API/report/?x=1",
            json!({}),
        );
        assert!(
            check_step(step, &w, &l, None).is_err(),
            "/API/report is not /api/report"
        );
        post(
            &mut l,
            "tc_5",
            "http://localhost:8080/api/report/?x=1",
            json!({}),
        );
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_5".into()))
        );
        // A file write whose content mentions the endpoint is not a POST to it.
        let mut l = Ledger::default();
        done(
            &mut l,
            "tc_1",
            "task.fs_write",
            json!({"path": "notes.md", "text": "will POST /api/report later"}),
            false,
            "ok",
        );
        done(
            &mut l,
            "tc_2",
            "task.fs_write",
            json!({"path": "/api/report", "text": "x"}),
            false,
            "ok",
        );
        assert!(
            check_step(step, &w, &l, None).is_err(),
            "an fs write is not an http write"
        );
        // The reverse: an http post to a file's name is not a file write.
        let mut l = Ledger::default();
        done(
            &mut l,
            "tc_1",
            "task.http_post",
            json!({"url": "out/a.txt"}),
            false,
            r#"{"status": 200}"#,
        );
        assert!(check_step("Write out/a.txt with the count", &w, &l, None).is_err());
        done(
            &mut l,
            "tc_2",
            "task.fs_write",
            json!({"path": "./project/out/a.txt", "text": "3"}),
            false,
            "ok",
        );
        assert!(
            check_step("Write out/a.txt with the count", &w, &l, None).is_err(),
            "another directory's out/a.txt is not out/a.txt"
        );
        done(
            &mut l,
            "tc_3",
            "task.fs_write",
            json!({"path": "./out/a.txt", "text": "3"}),
            false,
            "ok",
        );
        assert_eq!(
            check_step("Write out/a.txt with the count", &w, &l, None),
            Ok(Proof::Call("tc_3".into()))
        );
        // SQL: the table the statement writes to.
        let mut l = Ledger::default();
        done(
            &mut l,
            "tc_1",
            "task.sql_query",
            json!({"sql": "INSERT INTO orders_archive SELECT * FROM orders"}),
            false,
            "{}",
        );
        assert!(check_step("Insert a row into the orders table", &w, &l, None).is_err());
        done(
            &mut l,
            "tc_2",
            "task.sql_query",
            json!({"sql": "INSERT INTO Orders(a) VALUES (1)"}),
            false,
            "{}",
        );
        assert_eq!(
            check_step("Insert a row into the orders table", &w, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
        // A recipient is a field, not a word somewhere in the arguments.
        let mut l = Ledger::default();
        done(
            &mut l,
            "tc_1",
            "mail__send",
            json!({"to": "other@x.test", "text": "cc ops@x.test"}),
            false,
            "sent",
        );
        assert!(check_step("Email the summary to ops@x.test", &w, &l, None).is_err());
        done(
            &mut l,
            "tc_2",
            "mail__send",
            json!({"to": ["ops@x.test"], "text": "hi"}),
            false,
            "sent",
        );
        assert_eq!(
            check_step("Email the summary to ops@x.test", &w, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
    }

    #[test]
    fn write_steps_need_a_landed_write_that_names_their_target() {
        let step = "POST /api/report with body {\"n\": <count>}";
        let mut l = Ledger::default();
        let w = StepWork::default();
        assert!(check_step(step, &w, &l, None).is_err());
        done(
            &mut l,
            "tc_1",
            "task.sql_query",
            json!({"sql": "SELECT 1"}),
            false,
            "{}",
        );
        assert!(check_step(step, &w, &l, None).is_err());
        done(
            &mut l,
            "tc_2",
            "task.http_post",
            json!({"url": "/api/other"}),
            false,
            r#"{"status": 200}"#,
        );
        assert!(check_step(step, &w, &l, None).is_err());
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
        l.claim(&Proof::Call("tc_4".into()));
        assert!(check_step(step, &w, &l, None).is_err());
        let failed = StepWork {
            start: 0,
            last_failed: true,
            ..Default::default()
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
    fn untargeted_writes_count_only_inside_their_step_and_unknown_tools_not_at_all() {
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
        assert!(check_step(
            "Send the summary to the team",
            &StepWork::default(),
            &l,
            None
        )
        .is_ok());
        // A tool with no hint and no known name is not a write for a step that names no target.
        let mut u = Ledger::default();
        u.record("tc_1", "crm__touch", r#"{"id": 7}"#, None, "ok");
        assert!(check_step(
            "Send the summary to the team",
            &StepWork::default(),
            &u,
            None
        )
        .is_err());
    }

    #[test]
    fn a_write_and_reply_step_needs_both() {
        let step = "Email the summary to the team and reply with the id";
        let mut l = Ledger::default();
        let w = StepWork::default();
        // A reply alone is not enough.
        let e = check_step(step, &w, &l, Some("Sent. The id is 7.")).unwrap_err();
        assert!(e.contains("changes something"), "{e}");
        done(
            &mut l,
            "tc_1",
            "mail__send",
            json!({"to": "team@x.test"}),
            false,
            "sent",
        );
        // The write alone is not enough, and the model is told to reply, not to call a tool.
        let e = check_step(step, &w, &l, None).unwrap_err();
        assert!(
            e.contains("final reply") && e.contains("without calling a tool"),
            "{e}"
        );
        assert_eq!(
            check_step(
                step,
                &w,
                &l,
                Some("Sent. Let me know if you need more. ID 7")
            ),
            Ok(Proof::CallAndReply("tc_1".into()))
        );
        assert_eq!(
            Proof::CallAndReply("tc_1".into()).marker().as_deref(),
            Some("tc_1,reply")
        );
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
            Ok(Proof::Read("tc_1".into())),
            "names in read steps are guesses"
        );
        done(
            &mut l,
            "tc_2",
            "task.fs_read",
            json!({"path": "data/users.csv"}),
            true,
            "a,b",
        );
        let later = StepWork::starting_at(l.len());
        assert_eq!(
            check_step("Read data/users.csv", &later, &l, None),
            Ok(Proof::Read("tc_2".into()))
        );
        assert!(check_step("Read data/other.csv", &later, &l, None).is_err());
    }

    #[test]
    fn final_reply_needs_the_reply_and_never_a_tool() {
        let step = "End the reply with ANSWER: <count>";
        let l = Ledger::default();
        let w = StepWork {
            start: 0,
            last_failed: true,
            ..Default::default()
        };
        let e = check_step(step, &w, &l, None).unwrap_err();
        assert!(
            e.contains("final reply") && !e.contains("call a tool"),
            "{e}"
        );
        assert!(check_step(step, &w, &l, Some("  ")).is_err());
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

#[cfg(test)]
mod review_fixes {
    use super::*;
    use serde_json::json;

    fn rec(
        l: &mut Ledger,
        tc: &str,
        tool: &str,
        args: Value,
        hint: Option<bool>,
        res: &str,
    ) -> bool {
        l.record(tc, tool, &args.to_string(), hint, res)
    }

    #[test]
    fn a_read_and_a_post_in_one_turn_tick_both_steps() {
        // Both orders: the read step must take the read, never the POST, so the POST step
        // is still free (a claimed POST would push the model to post twice).
        for post_first in [false, true] {
            let mut l = Ledger::default();
            let sql = (
                "task__sql_query",
                json!({"sql": "SELECT count(*) FROM t"}),
                Some(true),
                r#"{"rows":[[3]]}"#,
            );
            let post = (
                "http__post",
                json!({"url": "/api/report", "body": "x"}),
                None,
                r#"{"status":201}"#,
            );
            let (a, b) = if post_first { (post, sql) } else { (sql, post) };
            rec(&mut l, "tc_1", a.0, a.1, a.2, a.3);
            rec(&mut l, "tc_2", b.0, b.1, b.2, b.3);
            let read_tc = if post_first { "tc_2" } else { "tc_1" };
            let post_tc = if post_first { "tc_1" } else { "tc_2" };
            let p1 = check_step(
                "Query data.db for the count",
                &StepWork::starting_at(0),
                &l,
                None,
            )
            .unwrap();
            assert_eq!(p1, Proof::Read(read_tc.into()), "post_first={post_first}");
            l.claim(&p1);
            assert_eq!(
                check_step(
                    "POST /api/report with the count",
                    &StepWork::starting_at(0),
                    &l,
                    None
                ),
                Ok(Proof::Call(post_tc.into())),
                "post_first={post_first}"
            );
        }
        // A write alone never proves a read step.
        let mut l = Ledger::default();
        rec(
            &mut l,
            "tc_1",
            "http__post",
            json!({"url": "/api/report"}),
            None,
            r#"{"status":201}"#,
        );
        assert!(check_step(
            "Query data.db for the count",
            &StepWork::starting_at(0),
            &l,
            None
        )
        .is_err());
    }

    #[test]
    fn arguments_can_only_downgrade_a_call() {
        let post = json!({"method": "POST", "url": "/api/report"});
        // A tool that declares readOnlyHint stays a read whatever the model asks for.
        let c = classify("web__fetch", &post, Some(true));
        assert_eq!((c.kind, c.via), (Kind::Read, Via::Http));
        let mut l = Ledger::default();
        rec(
            &mut l,
            "tc_1",
            "web__fetch",
            post.clone(),
            Some(true),
            r#"{"status":200}"#,
        );
        assert!(check_step("POST /api/report", &StepWork::starting_at(0), &l, None).is_err());
        let rpc = json!({"method": "DELETE", "url": "/api/report"});
        assert_eq!(classify("rpc__call", &rpc, Some(true)).kind, Kind::Read);
        // Downgrades still work, and a tool without a hint is unchanged.
        let get = json!({"method": "GET", "url": "/api/report"});
        assert_eq!(classify("web__fetch", &get, Some(false)).kind, Kind::Read);
        assert_eq!(classify("web__fetch", &post, None).kind, Kind::Write);
        assert_eq!(classify("web__fetch", &post, Some(false)).kind, Kind::Write);
        // The tool's own name decides, even if it also declares a read-only hint.
        assert_eq!(
            classify("web__http_post", &post, Some(true)).kind,
            Kind::Write
        );
    }

    #[test]
    fn file_targets_match_exactly_after_normalization() {
        let step = "Write out/a.txt with the totals";
        let check = |path: &str| {
            let mut l = Ledger::default();
            rec(
                &mut l,
                "tc_1",
                "fs__write_file",
                json!({"path": path, "content": "x"}),
                Some(false),
                r#"{"ok":true}"#,
            );
            check_step(step, &StepWork::starting_at(0), &l, None).is_ok()
        };
        for ok in ["out/a.txt", "./out/a.txt", "out/a.txt/", "././out/a.txt"] {
            assert!(check(ok), "{ok} is out/a.txt");
        }
        for bad in [
            "../../out/a.txt",
            "/etc/out/a.txt",
            "evil/out/a.txt",
            "project/out/a.txt",
            "out/../out/a.txt",
            "out/a.txt/../b.txt",
            "/out/a.txt",
            "out/A.txt",
            "out/a.txt.bak",
        ] {
            assert!(!check(bad), "{bad} is not out/a.txt");
        }
    }

    #[test]
    fn unknown_tools_named_like_lookups_never_prove_a_write() {
        // Many MCP servers omit annotations; a lookup must not satisfy a write step.
        let mut l = Ledger::default();
        rec(
            &mut l,
            "tc_1",
            "contacts__lookup",
            json!({"email": "ops@x.test"}),
            None,
            r#"{"name":"ops"}"#,
        );
        assert!(check_step(
            "Email the summary to ops@x.test",
            &StepWork::starting_at(0),
            &l,
            None
        )
        .is_err());
        let mut l = Ledger::default();
        rec(
            &mut l,
            "tc_1",
            "search__run",
            json!({"table": "orders"}),
            None,
            r#"{"hits":[]}"#,
        );
        assert!(check_step(
            "Insert a row into the orders table",
            &StepWork::starting_at(0),
            &l,
            None
        )
        .is_err());
        // An unknown tool that does not look things up still counts when it names the target.
        let mut l = Ledger::default();
        rec(
            &mut l,
            "tc_1",
            "mail__deliver",
            json!({"to": "ops@x.test"}),
            None,
            r#"{"queued":true}"#,
        );
        assert_eq!(
            check_step(
                "Email the summary to ops@x.test",
                &StepWork::starting_at(0),
                &l,
                None
            ),
            Ok(Proof::Call("tc_1".into()))
        );
        // A name with a change verb stays unknown, not a read.
        assert_eq!(
            classify("crm__get_or_create", &json!({}), None).kind,
            Kind::Unknown
        );
    }

    #[test]
    fn destructive_verbs_make_write_steps_never_think_steps() {
        for s in [
            "Drop the staging table",
            "Truncate the logs table",
            "Wipe the cache",
            "Restore the backup",
            "Reset the password for alice",
            "Kill the worker process",
            "Purge the old sessions",
            "Revert the migration",
        ] {
            assert_eq!(step_kind(s), StepKind::Write, "{s}");
            // No call at all, or a read, never ticks it.
            assert!(
                check_step(s, &StepWork::starting_at(0), &Ledger::default(), None).is_err(),
                "{s}"
            );
        }
        // A noun after an article is still not a verb.
        assert_ne!(step_kind("Read the reset instructions"), StepKind::Write);
    }

    #[test]
    fn redirect_parsing_survives_characters_that_change_length_when_lowercased() {
        // "İ" (2 bytes) lowercases to 3 bytes, so an index into the lowercase copy is not an
        // index into the text.
        assert_eq!(
            crate::steps::redirect_hint("İİİİİİİİİ moved to /é/x").as_deref(),
            Some("/é/x")
        );
        assert_eq!(crate::steps::redirect_hint("İ"), None);
        assert_eq!(
            crate::steps::redirect_hint("ǅǅǅǅ MOVED TO /api/x").as_deref(),
            Some("/api/x")
        );
        // From a result: no panic, and a non-ASCII address is refused.
        assert_eq!(
            redirect_target(r#"{"status":410,"error":"İİİ moved to /é"}"#),
            None
        );
        assert_eq!(
            redirect_target(r#"{"status":410,"error":"İİİ moved to /api/v2/x"}"#).as_deref(),
            Some("/api/v2/x")
        );
    }

    /// A small deterministic fuzz: Unicode and punctuation soup through the parsers that read
    /// untrusted text. Nothing may panic.
    #[test]
    fn unicode_soup_never_panics_the_parsers() {
        const PIECES: &[&str] = &[
            "İ",
            "ǅ",
            "é",
            "ß",
            "ǈ",
            "ﬃ",
            "日本",
            "🙂",
            "\u{0}",
            "\u{200d}",
            "\u{301}",
            "moved to ",
            "Location: ",
            "\"location\": \"",
            "redirected to ",
            "final reply",
            "reply with",
            "answer:",
            "/",
            "//",
            "..",
            "%2e",
            "@",
            ":",
            "http://",
            "https://h\\@x/",
            "?",
            "#",
            "{",
            "}",
            "\"",
            "'",
            " ",
            "\n",
            "POST ",
            "Drop ",
            "a",
            "Z",
            "9",
            "429",
            "status",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let n = (next() % 14) as usize;
            let s: String = (0..n)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect();
            let _ = crate::steps::redirect_hint(&s);
            let _ = crate::steps::needs_tool(&s);
            let _ = crate::steps::announces_action(&s);
            let _ = crate::steps::not_processed(&s);
            let _ = crate::steps::transient_error(&s);
            let _ = without_reply_cue(&s);
            let _ = is_final_reply(&s);
            let _ = step_kind(&s);
            let _ = step_targets(&s);
            let _ = norm_loc(&s);
            let _ = url_host(&s);
            let _ = looks_like_sql(&s);
            let _ = sql_is_write(&s);
            let _ = sql_write_tables(&s);
            let _ = clean_redirect_path(&s);
            let j = json!({"status": 410, "error": s.clone(), "location": s.clone()}).to_string();
            let _ = redirect_target(&j);
            let mut l = Ledger::default();
            l.record(
                "tc_1",
                "web__fetch",
                &json!({"url": s.clone(), "method": "POST"}).to_string(),
                None,
                &j,
            );
            let _ = check_step(&s, &StepWork::starting_at(0), &l, Some(&s));
        }
    }
}

#[cfg(test)]
mod followup_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_prefixed_text_does_not_land_a_write_or_unknown_call_but_a_read_is_unaffected() {
        assert!(error_prefixed("Error: nope"));
        assert!(error_prefixed("  Error from web.post: nope"));
        assert!(!error_prefixed("Errors: none"));
        assert!(!error_prefixed("ok"));
        let w = StepWork::starting_at(0);
        for (tool, hint) in [
            ("web__post", None),
            ("crm__sync", None),
            ("db__write", Some(false)),
        ] {
            let mut l = Ledger::default();
            let landed = l.record(
                "tc_1",
                tool,
                &json!({"url": "/api/refunds"}).to_string(),
                hint,
                "Error: refund rejected",
            );
            assert!(!landed, "{tool}");
            assert!(
                check_step("POST /api/refunds for order 77", &w, &l, None).is_err(),
                "{tool}"
            );
        }
        // A read whose content starts with "Error:" is still a successful read.
        let mut l = Ledger::default();
        assert!(l.record(
            "tc_1",
            "fs__read",
            &json!({"path": "notes.md"}).to_string(),
            Some(true),
            "Error: handling notes"
        ));
    }
}

#[cfg(test)]
mod step_check_fixes {
    //! Cases from the 3-seed OpenRouter rerun (qwen3.5-9b, planloopd fea9478b): steps that were
    //! read as writes, targets that no call could ever name, and refusals that told the model
    //! nothing it could act on.
    use super::*;
    use serde_json::json;

    fn kind(s: &str) -> StepKind {
        step_kind(s)
    }

    #[test]
    fn lookups_without_a_write_verb_are_reads_and_former_exception_steps_are_writes_as_on_main() {
        for s in [
            // d16: release is a path segment, not a verb. (With a bare noun after "next release" main's rule stands.)
            // d03: email is a noun here (the possessive is a noun marker).
            // Other nouns that are also write verbs.
            "Look up the update notes for 1.4",
            "Find the release that is open",
            "Fetch /api/v2/posts and list the titles",
            "List the open orders",
            "Check the status of the deploy",
            "Show the close button label",
        ] {
            assert!(matches!(kind(s), StepKind::Read | StepKind::Think), "{s}");
            assert!(!is_write_step(s), "{s}");
        }
        // Round 9: the exception is gone, so a verb inside a path or file name makes these
        // writes, as on main.
        for s in [
            "GET /api/release to get the new version and changes",
            "HEAD /api/release",
            "Get the next release from GET /api/release",
            "Read release.json to find the update date",
            "Read docs/set-up.md",
        ] {
            assert_eq!(kind(s), StepKind::Write, "{s}");
            assert!(is_write_step(s), "{s}");
        }
    }

    #[test]
    fn a_lookup_that_goes_on_to_change_something_is_still_a_write() {
        for s in [
            "Read the notes and write out.txt with the count",
            "Read the notes, write out.txt with the count",
            "Get the order, then refund it",
            "GET /api/orders and POST /api/refunds",
            "GET /api/orders to delete the stale ones",
            "Look up the customer so we can email them",
            "Find the release to update",
            "Query the table and drop it",
            "Read the log; truncate it",
            "Check the config and set the port to 8080",
            "Find the user. Delete the user",
            "1. Read the file then overwrite it",
            "Get /api/items and send the list to ops@corp.test",
            "Find order 7 \u{2014} cancel it",
            "Find order 7 - cancel it",
            "Read the file & delete it",
            "Read the file -> delete it",
            "Read it\u{2014}delete it",
            "Read the file (then delete it)",
            "Read the file\ndelete it",
        ] {
            assert!(is_write_step(s), "{s}");
            assert_ne!(kind(s), StepKind::Read, "{s}");
        }
    }

    #[test]
    fn steps_that_do_not_open_with_a_lookup_keep_their_write_verbs() {
        for s in [
            "POST /api/release",
            "DELETE /api/orders/5",
            "PUT /api/release/1 with the new notes",
            "Release the build",
            "Update imports in src/app.py",
            "Write out/release.json with the result",
            "Notify the manager",
            "Drop the staging table",
            "Wipe the cache",
            "Let's update the config",
        ] {
            assert_eq!(kind(s), StepKind::Write, "{s}");
        }
        // A noun after an article is still not a verb.
        assert_ne!(kind("Read the release notes"), StepKind::Write);
        assert_ne!(kind("Summarize the latest update"), StepKind::Write);
    }

    #[test]
    fn a_list_of_code_nouns_after_update_names_no_table() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        // d13: the model had rewritten all three files and was refused on a table "imports".
        assert!(tables(
            "Update imports, calls, and comments to use compute_tax instead of calc_tax"
        )
        .is_empty());
        assert!(tables("Update imports and calls in each file").is_empty());
        assert!(tables("Update the changelog").is_empty());
        assert!(tables("Update the readme with the new version").is_empty());
        // Real table steps still name their table.
        assert_eq!(
            tables("UPDATE orders SET status = 'paid' WHERE id = 7"),
            ["orders"]
        );
        assert_eq!(tables("Insert 3 rows into orders"), ["orders"]);
        assert_eq!(tables("Insert into orders (id) values (1)"), ["orders"]);
        assert_eq!(tables("Update the orders table"), ["orders"]);
        assert_eq!(tables("Delete from invoices where paid = 1"), ["invoices"]);
        assert_eq!(
            tables("Update customers set state = 'CA' in data.db"),
            ["customers"]
        );
    }

    #[test]
    fn a_date_format_is_not_a_target_a_write_must_name() {
        // Issue #13: main counts a date format as a path, and step_targets keeps it so a reply
        // step that names one is still a write. It is not a place a write can go, though.
        let vals = |v: Vec<Target>| v.into_iter().map(|t| t.value).collect::<Vec<_>>();
        for f in [
            "month/day/year",
            "day/month/year",
            "mm/dd/yyyy",
            "dd/mm/yyyy",
            "MM/DD/YYYY",
            "YYYY/MM/DD",
            "yyyy/mm/dd",
            "M/D/YYYY",
            "mm/dd/yy",
            "DD/MM/YYYY",
        ] {
            let step = format!("Format dates as {f}");
            assert_eq!(vals(step_targets(&step)), [f], "{f}");
            assert!(proof_targets(&step).is_empty(), "{f}");
        }
        // Real paths and URL paths stay, including ones that contain date words.
        for (step, want) in [
            ("Write src/main.rs", "src/main.rs"),
            ("POST /api/v1/users", "/api/v1/users"),
            ("Write logs/year/2024.txt", "logs/year/2024.txt"),
            ("Write to day/month", "day/month"),
            ("Write to m/d", "m/d"),
            ("Write out/dates.csv", "out/dates.csv"),
            ("Write reports/mm/dd/yyyy.md", "reports/mm/dd/yyyy.md"),
        ] {
            assert!(
                vals(proof_targets(step)).contains(&want.to_string()),
                "{step}: {:?}",
                proof_targets(step)
            );
        }
        // A write step that names a real file and a date format needs the write to that file.
        let step = "Write the corrected dates to out/dates.txt, dates formatted as mm/dd/yyyy";
        assert_eq!(vals(proof_targets(step)), ["out/dates.txt"]);
        let w = StepWork::starting_at(0);
        let mut l = Ledger::default();
        l.record(
            "tc_1",
            "task__fs_write",
            &json!({"path": "other.txt", "content": "x"}).to_string(),
            None,
            "ok",
        );
        assert!(check_step(step, &w, &l, None).is_err());
        l.record(
            "tc_2",
            "task__fs_write",
            &json!({"path": "out/dates.txt", "content": "x"}).to_string(),
            None,
            "ok",
        );
        assert!(check_step(step, &w, &l, None).is_ok());

        // A write step whose only target is a date format takes any landed write made since the
        // step began, like a write step with no target, and is never ticked by a read or a reply.
        let step = "Save the summary, with dates as MM/DD/YYYY";
        assert_eq!(kind(step), StepKind::Write, "{:?}", kind(step));
        assert_eq!(vals(step_targets(step)), ["MM/DD/YYYY"]);
        assert!(proof_targets(step).is_empty());
        let l = Ledger::default();
        assert!(check_step(step, &w, &l, Some("Saved.")).is_err());
        let mut l = Ledger::default();
        l.record(
            "tc_1",
            "task__fs_read",
            &json!({"path": "notes.txt"}).to_string(),
            None,
            "notes",
        );
        assert!(
            check_step(step, &w, &l, None).is_err(),
            "a read is not a write"
        );
        l.record(
            "tc_2",
            "task__fs_write",
            &json!({"path": "summary.txt", "content": "x"}).to_string(),
            None,
            "ok",
        );
        assert!(check_step(step, &w, &l, None).is_ok());

        // Issue #12 stays fixed: a reply step that names a date format is still a write.
        assert_eq!(step_kind("Write the answer as mm/dd/yyyy"), StepKind::Write);
        assert!(!is_final_reply("Write the answer as mm/dd/yyyy"));
    }

    #[test]
    fn a_date_format_is_not_a_path() {
        // d15 s0: "... where the format is month/day/year" named a path no call could touch, so
        // the step needed a read of "month/day/year" and the run ended unproven.
        let step = "Rewrite every joined date as YYYY-MM-DD where the format is month/day/year";
        assert!(
            branch_targets(step).is_empty(),
            "{:?}",
            branch_targets(step)
        );
        assert_eq!(kind(step), StepKind::Think);
        assert!(branch_targets("Convert mm/dd/yyyy and dd/mm/yyyy dates").is_empty());
        assert!(branch_targets("Answer yes/no or true/false").is_empty());
        // Real paths still count, including ones that merely contain those words.
        assert_eq!(branch_targets("Read data/people.csv").len(), 1);
        assert_eq!(branch_targets("Read logs/year/2024.txt").len(), 1);
        assert_eq!(branch_targets("List year/notes").len(), 1);
    }

    #[test]
    fn no_tools_needed_is_read_from_the_request() {
        for g in [
            "Who owns the fish? No tools are needed. End your reply with ANSWER: <name>.",
            "Answer from the text alone, without using tools.",
            "Please do not use any tools for this one",
            "No tool is needed here",
            "Don\u{2019}t use any tools.",
        ] {
            assert!(goal_needs_no_tools(g), "{g}");
        }
        for g in [
            "Write out/answer.txt with the result",
            "Use the fewest tools you can",
            "Read notes.md and tell me what it says",
            "Tools are listed in docs/tools.md; summarize them",
        ] {
            assert!(!goal_needs_no_tools(g), "{g}");
        }
    }

    #[test]
    fn on_a_no_tool_task_the_made_up_write_step_is_done_by_plan_done_and_the_reply_step_by_the_reply(
    ) {
        let l = Ledger::default();
        let mut w = StepWork::starting_at(0);
        let step = "Write out/final_answer.txt with the name Ana as the owner of the fish.";
        assert!(
            check_step(step, &w, &l, None).is_err(),
            "with tools it needs the write"
        );
        w.no_tools = true;
        assert_eq!(check_step(step, &w, &l, None), Ok(Proof::Nothing));
        assert_eq!(
            check_step("Read docs/policy.md", &w, &l, None),
            Ok(Proof::Nothing)
        );
        // A step that also asks for the reply still needs the reply, and a final-reply step too.
        let both = "Write out/answer.txt and end the reply with ANSWER: <name>";
        assert_eq!(kind(both), StepKind::WriteAndReply);
        assert!(check_step(both, &w, &l, None).is_err());
        assert_eq!(
            check_step(both, &w, &l, Some("ANSWER: Ana")),
            Ok(Proof::Reply)
        );
        let fin = "End your reply with ANSWER: <name>";
        assert!(check_step(fin, &w, &l, None).is_err());
        assert_eq!(
            check_step(fin, &w, &l, Some("ANSWER: Ana")),
            Ok(Proof::Reply)
        );
    }

    #[test]
    fn the_refusal_says_what_counts_and_where_the_writes_went() {
        let mut l = Ledger::default();
        let w = StepWork::starting_at(0);
        let step = "Write out/cart.json with the selected product names";
        // Nothing written yet.
        let e = check_step(step, &w, &l, None).unwrap_err();
        assert!(
            e.contains("no write that names out/cart.json has succeeded yet"),
            "{e}"
        );
        assert!(
            e.contains("exactly out/cart.json") && e.contains("No write has succeeded yet"),
            "{e}"
        );
        // A write to another path: the refusal names it.
        l.record(
            "tc_1",
            "task__fs_write",
            &json!({"path": "cart.json", "content": "[]"}).to_string(),
            Some(false),
            "wrote 2 chars",
        );
        let e = check_step(step, &w, &l, None).unwrap_err();
        assert!(
            e.contains("Your writes so far went to \x60cart.json\x60, not to out/cart.json"),
            "{e}"
        );
        // It stays refused: integrity does not move.
        l.record(
            "tc_2",
            "task__fs_write",
            &json!({"path": "./out/cart.json", "content": "[]"}).to_string(),
            Some(false),
            "wrote 2 chars",
        );
        assert_eq!(
            check_step(step, &w, &l, None),
            Ok(Proof::Call("tc_2".into()))
        );
    }

    #[test]
    fn write_places_lists_landed_writes_without_repeats_and_never_a_read() {
        let mut l = Ledger::default();
        for (i, p) in ["a.txt", "a.txt", "b.txt"].iter().enumerate() {
            l.record(
                &format!("tc_{i}"),
                "task__fs_write",
                &json!({"path": p, "content": "x"}).to_string(),
                Some(false),
                "ok",
            );
        }
        l.record(
            "tc_r",
            "task__fs_read",
            &json!({"path": "c.txt"}).to_string(),
            Some(true),
            "x",
        );
        l.record(
            "tc_f",
            "http__post",
            &json!({"url": "/api/x"}).to_string(),
            None,
            r#"{"status":500}"#,
        );
        assert_eq!(l.write_places(0), ["a.txt", "b.txt"]);
        assert_eq!(l.write_places(2), ["b.txt"]);
        assert!(l.write_places(99).is_empty());
    }

    #[test]
    fn refusal_advice_escalates_and_the_guard_trips_at_the_limit() {
        assert_eq!(crate::steps::refusal_advice(1), "");
        let two = crate::steps::refusal_advice(2);
        assert!(
            two.contains("refusal 2 of 4") && two.contains("Do not call plan.done again"),
            "{two}"
        );
        let three = crate::steps::refusal_advice(3);
        assert!(
            three.contains("refusal 3 of 4") && three.contains("reply to the user without a tool"),
            "{three}"
        );
        assert_eq!(crate::steps::MAX_SAME_REFUSALS, 4);
    }
}

#[cfg(test)]
mod fail_closed {
    //! The review of #11: no step that changes something may tick without the change.
    use super::*;

    fn kind(s: &str) -> StepKind {
        step_kind(s)
    }

    #[test]
    fn a_write_verb_anywhere_in_a_read_led_step_counts() {
        for s in [
            "Check the balance and fully refund the order",
            "Read the file and then carefully update it",
            "List the files and permanently delete the old ones",
            "Review the PR and then squash merge it",
            "Check whether it exists, otherwise create it",
            "GET /a POST /b",
            "GET /x | POST /y",
            "Read the file.Delete it",
            "Verify the build and automatically deploy it",
            "Check it and re-send the email",
            "Query the db and then bulk insert the result into reports",
            "Get the user and kindly notify them",
            "Read the file and just delete it",
            "Read it, optionally update it",
            "Check whether the file exists, otherwise create it",
            "GET /api/orders POST /api/refunds",
            "Read the log and re-upload it",
            "Read the log and re-post it",
            "Look up the order and quietly update the row",
        ] {
            assert!(is_write_step(s), "{s}");
            assert!(
                !matches!(kind(s), StepKind::Read | StepKind::Think),
                "{s}: {:?}",
                kind(s)
            );
        }
    }

    #[test]
    fn a_noun_after_a_noun_marker_is_still_not_a_verb_in_a_lookup() {
        for s in [
            "Read the file and the release notes",
            "Check the status of the deploy",
            "Find the latest update",
        ] {
            assert!(!is_write_step(s), "{s}");
        }
    }

    #[test]
    fn slashed_verbs_count_and_name_no_path() {
        for s in [
            "Create/overwrite out/report.md",
            "Add/update the entry in config/app.json",
            "Insert/upsert rows into orders",
            "Check/update the config",
        ] {
            assert!(is_write_step(s), "{s}");
        }
        assert!(branch_targets("Create/overwrite out/report.md")
            .iter()
            .all(|t| t.value == "out/report.md"));
        assert!(branch_targets("Insert/upsert rows into orders")
            .iter()
            .any(|t| t.kind == TargetKind::Table && t.value == "orders"));
        // A directory made of words is still a path.
        assert_eq!(branch_targets("Write the notes to docs/guide").len(), 1);
    }

    #[test]
    fn the_narrowed_lists_leave_word_pair_directories_as_paths() {
        for s in [
            "Write to old/new",
            "Write to input/output",
            "Write to start/end",
            "Write to before/after",
            "Write to m/d",
            "Write to d/m",
            "Write to y/m/d",
            "Write to key/value",
            "Write to pass/fail",
            "Write to on/off",
        ] {
            assert_eq!(branch_targets(s).len(), 1, "{s}: {:?}", branch_targets(s));
        }
        for s in [
            "Answer yes/no",
            "Answer true/false",
            "Read and/or write the file",
            "Format dates as month/day/year",
            "Format dates as mm/dd/yyyy",
        ] {
            assert!(branch_targets(s).is_empty(), "{s}: {:?}", branch_targets(s));
        }
    }

    #[test]
    fn a_date_format_needs_a_part_of_two_letters() {
        for st in [
            "Rewrite joined dates from M/D/YYYY to YYYY-MM-DD format",
            "Format as mm/dd/yyyy",
            "Format as d/m/yyyy",
        ] {
            assert!(
                branch_targets(st).is_empty(),
                "{st}: {:?}",
                branch_targets(st)
            );
        }
        for st in ["Write to m/d", "Write to d/m", "Write to y/m/d"] {
            assert_eq!(branch_targets(st).len(), 1, "{st}");
        }
    }

    #[test]
    fn a_table_is_named_only_by_a_step_that_changes_something() {
        let tables = |st: &str| {
            branch_targets(st)
                .iter()
                .filter(|t| t.kind == TargetKind::Table)
                .count()
        };
        assert_eq!(tables("Convert the 5-minute wait into seconds"), 0);
        assert_eq!(tables("Convert the settings into one JSON object"), 0);
        assert_eq!(tables("Insert the row into orders"), 1);
    }

    #[test]
    fn no_tools_is_a_plain_statement_about_the_whole_task() {
        for g in [
            "Who owns the fish? No tools are needed. End your reply with ANSWER: <name>.",
            "No tools are needed to work it out.",
            "Answer from the text alone, without using tools.",
            "Please do not use any tools for this one",
            "Don\u{2019}t use any tools.",
        ] {
            assert!(goal_needs_no_tools(g), "{g}");
        }
        for g in [
            "Compute 6*7, no tools are needed for the arithmetic, then write the number to out/a.txt",
            "No tools are needed to work it out. Then write out/a.txt",
            "Compute 6*7, no tools are needed, then save the number",
            "Make no tool calls to prod",
            "No tool calls to prod. Then email ops@corp.test",
            "Do not use tools other than fs_write",
            "No tools are needed other than the calculator",
            "Without tools on prod, answer from the logs",
            "Do not use tools for prod writes",
        ] {
            assert!(!goal_needs_no_tools(g), "{g}");
        }
        assert!(!says_no_tools("No tool calls to prod"));
        assert!(!says_no_tools("Do not use tools other than X"));
    }

    #[test]
    fn a_step_with_a_target_the_user_named_is_never_waived() {
        let l = Ledger::default();
        let mut w = StepWork::starting_at(0);
        // The engine only sets this for a request with no target and no write verb.
        w.no_tools = goal_needs_no_tools("Compute 6*7, no tools are needed, then write out/a.txt");
        assert!(!w.no_tools);
        assert!(check_step("Write out/a.txt with the result", &w, &l, None).is_err());
        // A lookup that says in its own words that it needs no tool is thought, not read.
        let s = "Read the list in your head, no tools are needed";
        assert_eq!(
            check_step(s, &StepWork::starting_at(0), &l, None),
            Ok(Proof::Nothing)
        );
        // A step that changes something is not waived by its own words.
        let s = "Write out/a.txt, no tools are needed";
        assert!(check_step(s, &StepWork::starting_at(0), &l, None).is_err());
    }

    #[test]
    fn table_after_update_or_into_is_kept_without_a_sql_cue() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        assert_eq!(tables("Update accounts to disable user 7"), ["accounts"]);
        assert_eq!(tables("Update orders, setting status to paid"), ["orders"]);
        assert_eq!(
            tables("Insert the row into orders, using step 2's values"),
            ["orders"]
        );
        assert_eq!(
            tables("Update users set role='x' for all superusers, admins"),
            ["users"]
        );
        // Parts of a program, paths and files still name no table.
        assert!(tables("Update imports, calls, and comments").is_empty());
        assert!(tables("Update src/app.py to use compute_tax").is_empty());
        assert!(tables("Write the result into out/a.txt").is_empty());
        assert!(tables("Update the changelog").is_empty());
    }
}

#[cfg(test)]
mod review_two {
    //! The second review of #11: what was a write on main must still be one, outside a lookup
    //! step, and every gap it found stays closed.
    use super::*;

    fn kind(s: &str) -> StepKind {
        step_kind(s)
    }

    fn writes(list: &[&str]) {
        for s in list {
            assert!(is_write_step(s), "{s}");
            assert!(
                matches!(kind(s), StepKind::Write | StepKind::WriteAndReply),
                "{s}: {:?}",
                kind(s)
            );
        }
    }

    #[test]
    fn the_wider_noun_list_is_for_lookups_only() {
        writes(&[
            "Next, send the report to ops@corp.test",
            "Next, delete out/a.txt",
            "Do the same: delete /tmp/x",
            "Same again: update orders set a=1",
        ]);
        // Inside a lookup the same words still make a noun.
        // "Check" does not open a lookup in main's own step rules, so main's rule stands.
        assert!(is_write_step("Check the next release"));
        // "refund" is not a noun-like verb, so the possessive does not hide it: main counts this
        // as a write, and so does this rule (review 4).
        assert!(is_write_step("Look up the order's refund"));
    }

    #[test]
    fn verbs_inside_paths_count_outside_a_lookup_and_not_inside_one() {
        writes(&[
            "Load the data.csv, drop the empty rows",
            "Take the report.csv, delete row 3",
            "Execute delete_old.sql",
            "Call /api/orders/7/cancel",
            "Hit /api/refund for order 7",
            "Run scripts/deploy.sh",
            "Call task.fs_write with path out/a.txt",
        ]);
        // Round 9: a verb inside a path or file name counts, as on main.
        for s in [
            "Read docs/set-up.md",
            "GET /api/release",
            "Read release.json to find the update date",
        ] {
            assert!(is_write_step(s), "{s}");
        }
    }

    #[test]
    fn a_sentence_run_together_is_split_in_any_case_and_before_the_reply_cue() {
        writes(&[
            "Read the file.Delete it",
            "Read the file.delete it",
            "Read the file.DELETE it",
            "Check the balance.Refund it and reply with done",
            "GET /a POST /b and reply with the id",
        ]);
        assert_eq!(
            kind("Check the balance.Refund it and reply with done"),
            StepKind::WriteAndReply
        );
        assert_eq!(
            kind("GET /a POST /b and reply with the id"),
            StepKind::WriteAndReply
        );
        // A file name is not a sentence.
        assert!(!is_write_step("Read config.log and report.csv"));
        assert!(!is_write_step("Read the README.MD"));
    }

    #[test]
    fn a_sql_step_keeps_its_table() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        assert_eq!(tables("UPDATE settings SET theme='dark'"), ["settings"]);
        assert_eq!(
            tables("INSERT INTO comments (id, body) VALUES (1, 'x')"),
            ["comments"]
        );
        assert_eq!(tables("Insert the row into results"), ["results"]);
        assert_eq!(
            tables("Insert into orders(id, total) VALUES (1,2)"),
            ["orders"]
        );
        // With no SQL cue a part of a program is still no table.
        assert!(tables("Update imports, calls, and comments").is_empty());
        assert!(tables("Update the settings").is_empty());
    }

    #[test]
    fn a_condition_before_an_ambiguous_verb_in_a_lookup_makes_it_a_write() {
        writes(&[
            "Check the card; if valid charge $5",
            "Check stock, if low place order 55",
            "Read the tickets and when ready close #12",
            "Fetch the config and afterwards set port 8080",
            "Read the log and otherwise archive it",
            "Check it, unless it is old push it",
        ]);
        // No condition and no verb use: a noun.
        let s = "Find the release that is open";
        assert!(!is_write_step(s), "{s}");
    }

    #[test]
    fn the_waiver_reaches_only_a_file_the_planner_made_up_on_a_question() {
        for g in [
            "No tools are needed. Persist the answer.",
            "No tools are needed. Apply the fix.",
            "No tools are needed. Upsert the answer into sales.",
            "No tools are needed. Memorialize the answer.",
            "No tools are needed. Next, email the team the answer.",
            "No tools are needed. Make the answer available to the team.",
            "No tools are needed. Rewrite the intro below. Hello there.",
            "Make no tool calls to prod",
        ] {
            assert!(!goal_needs_no_tools(g), "{g}");
        }
        assert!(goal_needs_no_tools(
            "Who owns the fish? No tools are needed. End your reply with ANSWER: <name>."
        ));
        let l = Ledger::default();
        let mut w = StepWork::starting_at(0);
        w.no_tools = true;
        // A file or no target is waived; a URL, a table, a recipient and an HTTP write are not.
        assert_eq!(
            check_step("Write out/answer.txt with the answer", &w, &l, None),
            Ok(Proof::Nothing)
        );
        for s in [
            "Patch /api/fix with the answer",
            "Update sales with the answer",
            "Send the answer to ops@corp.test",
            "POST the answer",
            "Delete out/old.txt",
        ] {
            assert!(check_step(s, &w, &l, None).is_err(), "{s}");
        }
    }

    #[test]
    fn a_directory_with_a_verb_first_is_a_path_and_only_a_verb_pair_is_not() {
        assert_eq!(
            branch_targets("Write the totals to release/notes")
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>(),
            ["release/notes"]
        );
        assert_eq!(branch_targets("Create the file share/docs").len(), 1);
        assert_eq!(branch_targets("Write to update/logs").len(), 1);
        assert!(branch_targets("Create/overwrite the report").is_empty());
        assert!(branch_targets("Add/update the entry").is_empty());
        assert!(branch_targets("Insert/upsert rows").is_empty());
    }

    #[test]
    fn the_added_verbs_are_writes_and_the_noun_uses_are_not() {
        writes(&[
            "Upsert rows into sales",
            "Rewrite out/a.txt",
            "Apply the fix",
            "Persist the answer",
            "Store the result in out/a.txt",
            "Export the data",
            "Ping the server",
            "Text Ana the code",
            "Mark order 5 as shipped",
            "Copy a.txt to b.txt",
            "mv a.txt b.txt",
            "rm out/a.txt",
            "Nuke the cache",
            "Scrub the logs",
            "Discard the draft",
            "Generate out/report.md",
            "Dump the table",
            "Log the result",
            "Record the answer",
            "Make the file",
            "Reload the service",
            "Issue a refund",
            "Issue a refund for order 7",
            "Get order 5 and issue a refund",
            "Read the file and rewrite it",
            "Read the file and generate out/r.md",
            "Read the log and log the result",
        ]);
        for s in [
            "Parse the log file",
            "Filter log lines by level",
            "Summarize each record",
            "Make sure the file exists",
            "Read the text of the policy",
            "Count the records",
            "Compare the two copies",
            // Computing, not writing: recorded d11 and d15 steps.
            "Generate password 1 that follows every rule",
            "Rewrite every joined date as YYYY-MM-DD where the format is month/day/year",
        ] {
            assert!(!is_write_step(s), "{s}");
        }
    }

    #[test]
    fn the_d03_and_d16_lookup_steps_are_writes_as_on_main() {
        // Round 9: the exception is gone, so these are writes, as on main.
        for s in [
            "GET /api/release for the new version and its list of changes",
            "Get the next release from GET /api/release",
            "HEAD /api/release",
        ] {
            assert_eq!(kind(s), StepKind::Write, "{s}");
        }
    }
}

#[cfg(test)]
mod review_three {
    use super::*;

    #[test]
    fn a_bare_then_or_also_is_a_cue_not_an_adverb() {
        for s in [
            "check /api/status then post /api/alert",
            "Get /api/x then Post /api/y",
            "GET /api/a then PUT /api/b",
            "Look up the id then email ops@x.test",
            "Check the order then charge $5",
            "Read the file also update it",
        ] {
            assert!(is_write_step(s), "{s}");
        }
        for a in ADVERBS {
            assert!(!VERB_CUES.contains(a), "{a} is both an adverb and a cue");
        }
    }

    #[test]
    fn glued_http_verbs_after_a_path_are_writes_and_plain_commas_are_untouched() {
        for s in [
            "GET /api/x;DELETE /api/y",
            "GET /api/x,POST /api/y",
            "GET /api/x\u{2192}POST /api/y",
            "GET /api/x->POST /api/y",
            "GET /api/x=>PUT /api/y",
            "Read data/a.csv,delete it",
        ] {
            assert!(is_write_step(s), "{s}");
        }
        // A bare noun after the verb is not "no object": main's rule stands.
        assert_eq!(
            step_kind("GET /api/release to get the next release details"),
            StepKind::Write
        );
    }

    #[test]
    fn schema_qualified_tables_and_year_month() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        assert_eq!(tables("insert into public.orders values (1)"), ["orders"]);
        assert_eq!(
            tables("update public.settings set theme='dark'"),
            ["settings"]
        );
        assert_eq!(branch_targets("Write the notes to year/month").len(), 1);
        assert_eq!(branch_targets("Write to month/year").len(), 1);
        assert!(branch_targets("Format dates as month/day/year").is_empty());
        assert!(branch_targets("Format dates as M/D/YYYY").is_empty());
        assert!(is_write_step("Read config.json; port set to 8080"));
    }
}

#[cfg(test)]
mod review_four {
    use super::*;

    #[test]
    fn next_hides_only_noun_like_verbs_and_is_a_cue_next_to_a_break() {
        for s in [
            "Check the order. Next: refund it",
            "Check the order next, refund it",
            "Check the order and next refund it",
            "Look up the user (next: delete the account)",
            "Check the order next delete it",
            "Check the order, next, refund it",
            "Look up the order; next, charge $5",
            "Look up the order; next email ops@x.test",
            "Read the notes and its write out.txt",
            "Read the notes and their delete the old ones",
        ] {
            assert!(is_write_step(s), "{s}");
        }
        // Round 9: main's answer stands, and main calls these writes.
        for s in [
            "List the next update",
            "Read the next post",
            "GET /api/release for the next release",
        ] {
            assert!(is_write_step(s), "{s}");
        }
    }

    #[test]
    fn a_verb_after_a_glued_break_starts_a_clause() {
        for s in [
            "Read data/a.csv;update data/b.csv",
            "Read config.json,set port 8080",
            "Read data/a.csv,email ops@x.test",
            "Read data/a.csv;post /api/x",
        ] {
            assert!(is_write_step(s), "{s}");
        }
    }

    #[test]
    fn brackets_dates_and_modals() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        assert_eq!(tables("Insert into [dbo].[orders] values (1)"), ["orders"]);
        assert_eq!(
            tables("insert into \x60public\x60.\x60orders\x60 values (1)"),
            ["orders"]
        );
        for s in ["day/month", "day/day", "dd/mm", "day/dd", "month/day"] {
            assert_eq!(
                branch_targets(&format!("Write the notes to {s}")).len(),
                1,
                "{s}"
            );
        }
        for s in [
            "month/day/year",
            "M/D/YYYY",
            "mm/dd/yyyy",
            "day/month/year",
            "dd/mm/yyyy",
        ] {
            assert!(
                branch_targets(&format!("Format dates as {s}")).is_empty(),
                "{s}"
            );
        }
        assert!(is_write_step("Read config.json; the port should be set"));
        assert!(is_write_step("Read config.json; the port must be set"));
        // "updated" is a participle, not the verb "update", so the modal rule does not reach it.
        assert!(!is_write_step("Check the config; it needs to be updated"));
    }
}

#[cfg(test)]
mod issue_14_action_paths {
    use super::*;

    /// Issue #14: a lookup word followed by a path whose segments include a write verb
    /// ("Query /api/cache/clear") is a write, because a write verb counts anywhere, paths
    /// included, and the noun-use exception that once made these reads was removed. Every HTTP
    /// method on such a path is a write; the same lookup word on a path with no write verb is a
    /// read.
    #[test]
    fn a_lookup_on_an_action_looking_path_is_a_write_whatever_the_method() {
        for s in [
            "Query /api/cache/clear",
            "Fetch /api/jobs/9/archive",
            "Get /api/orders/7/close",
            "GET /api/cache/clear",
            "HEAD /api/cache/clear",
            "Read /api/cache/clear",
            "List /api/jobs/9/archive",
            "Fetch the data from /api/users/3/delete",
            "POST /api/cache/clear",
            "PUT /api/orders/7/close",
            "PATCH /api/orders/7/close",
            "DELETE /api/jobs/9/archive",
            "Call POST /api/cache/clear",
            "Send a DELETE to /api/jobs/9/archive",
            "Get /api/cache/clear and then clear it",
        ] {
            assert!(is_write_step(s), "{s}");
            assert_eq!(step_kind(s), StepKind::Write, "{s}");
        }
        for s in [
            "GET /api/users",
            "Get /api/users/7",
            "Fetch /api/reports",
            "Query /api/search?q=x",
            "Read /api/users",
        ] {
            assert!(!is_write_step(s), "{s}");
            assert_eq!(step_kind(s), StepKind::Read, "{s}");
        }
    }
}

#[cfg(test)]
mod generated_variants {
    //! Structural guard against the whack-a-mole of reviews 1 to 4. Every write sentence in the
    //! tests of all rounds is varied by swapping its joiner, by putting each marker word (main's
    //! noun markers, the wider noun markers, the adverbs and the cue words) in front of each
    //! write verb, and by changing case. A variant that main (84203a5) classifies as a write must
    //! still be a write here.
    use super::*;

    /// A frozen copy of main's (84203a5) `step_targets` and what it uses: `words`, `url_host`,
    /// `norm_loc` and `FILE_EXTS`, copied verbatim from main. The parity oracle reads main's
    /// targets from here, not from the live port in main_rules.rs, so a change to the port cannot
    /// move the oracle with it. The target-parity test only guards the union: it checks that
    /// `step_targets` keeps every target this copy finds.
    #[allow(dead_code)]
    mod frozen_main_targets {
        use super::super::{Target, TargetKind};

        pub fn url_host(s: &str) -> Option<String> {
            let s = s.trim();
            let (_, rest) = s.split_once("://")?;
            let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
            let auth = auth.rsplit('@').next().unwrap_or(auth);
            let host = if auth.starts_with('[') {
                auth.split(']')
                    .next()
                    .unwrap_or(auth)
                    .trim_start_matches('[')
            } else {
                auth.split(':').next().unwrap_or(auth)
            };
            (!host.is_empty()).then(|| host.to_lowercase())
        }

        /// A location without scheme and host, query or fragment, ./ prefix and trailing slash. Paths
        /// keep their case: /API/refunds is not /api/refunds.
        pub fn norm_loc(s: &str) -> String {
            let mut s = s.trim().to_string();
            if let Some((_, rest)) = s.split_once("://") {
                s = rest
                    .find('/')
                    .map(|i| rest[i..].to_string())
                    .unwrap_or_else(|| "/".into());
            }
            if let Some(i) = s.find(['?', '#']) {
                s.truncate(i);
            }
            while let Some(r) = s.strip_prefix("./") {
                s = r.to_string();
            }
            while s.len() > 1 && s.ends_with('/') {
                s.pop();
            }
            s
        }

        const FILE_EXTS: &[&str] = &[
            "md", "csv", "json", "db", "txt", "yaml", "yml", "log", "sql", "html", "toml", "xml",
            "tsv", "pdf", "ini", "cfg",
        ];

        fn words(s: &str) -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        }

        pub fn step_targets(step: &str) -> Vec<Target> {
            let mut out: Vec<Target> = Vec::new();
            fn push(t: Target, out: &mut Vec<Target>) {
                if !out.contains(&t) {
                    out.push(t);
                }
            }
            for raw in step.split_whitespace() {
                let w = raw.trim_matches(|c: char| ",.;:()\"'\x60[]".contains(c));
                if w.len() < 3 || w.contains('<') || w.contains('{') || w.contains('}') {
                    continue;
                }
                let w = w.trim_end_matches(|c: char| ",.;:".contains(c));
                if w.contains('@') && w.contains('.') && !w.starts_with('@') && !w.contains('/') {
                    push(
                        Target {
                            kind: TargetKind::Person,
                            value: w.to_lowercase(),
                            host: None,
                        },
                        &mut out,
                    );
                    continue;
                }
                let loc = norm_loc(w);
                if loc.len() < 3 {
                    continue;
                }
                let file = loc.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty() && FILE_EXTS.contains(&ext.to_lowercase().as_str())
                });
                const NOT_PATHS: &[&str] =
                    &["and/or", "read/write", "n/a", "w/o", "i/o", "either/or"];
                let slash = loc.contains('/') && !NOT_PATHS.contains(&loc.as_str());
                let kind = if file {
                    TargetKind::File
                } else if slash && loc.starts_with('/') {
                    TargetKind::Url
                } else if slash {
                    TargetKind::Path
                } else {
                    continue;
                };
                push(
                    Target {
                        kind,
                        value: loc,
                        host: url_host(w),
                    },
                    &mut out,
                );
            }
            // Tables: "into orders", "update orders", "delete from orders", "the orders table".
            let ws = words(step);
            const SKIP: &[&str] = &[
                "the", "a", "an", "all", "each", "every", "rows", "row", "table", "database", "db",
                "it", "this", "that", "them", "its", "their", "new", "our", "my", "your", "plan",
                "reply", "answer", "step", "count", "total", "status",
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
                    if !SKIP.contains(&t.as_str()) && t.len() >= 3 {
                        push(
                            Target {
                                kind: TargetKind::Table,
                                value: t,
                                host: None,
                            },
                            &mut out,
                        );
                    }
                }
            }
            out
        }
    }

    /// Main's write verbs and noun markers (84203a5), so "main says write" is computed, not stored.
    const MAIN_VERBS: &[&str] = &[
        "post",
        "put",
        "patch",
        "send",
        "submit",
        "create",
        "write",
        "save",
        "insert",
        "update",
        "delete",
        "remove",
        "pay",
        "cancel",
        "book",
        "append",
        "rename",
        "notify",
        "email",
        "upload",
        "publish",
        "charge",
        "refund",
        "transfer",
        "fix",
        "replace",
        "set",
        "change",
        "modify",
        "edit",
        "add",
        "bump",
        "place",
        "archive",
        "deploy",
        "approve",
        "reject",
        "close",
        "reopen",
        "invite",
        "share",
        "forward",
        "merge",
        "move",
        "assign",
        "schedule",
        "enable",
        "disable",
        "grant",
        "revoke",
        "release",
        "push",
        "commit",
        "rollback",
        "restart",
        "subscribe",
        "unsubscribe",
        "purchase",
        "buy",
        "drop",
        "truncate",
        "wipe",
        "restore",
        "reset",
        "kill",
        "purge",
        "erase",
        "destroy",
        "terminate",
        "uninstall",
        "revert",
        "flush",
        "overwrite",
        "clear",
        "rotate",
        "stop",
    ];
    const MAIN_NOUNISH: &[&str] = &[
        "the", "a", "an", "latest", "new", "this", "that", "last", "any", "no", "your", "my",
    ];

    /// Marker words put in front of a verb: main's noun markers, the wider ones, the adverbs and
    /// the cue words.
    const MARKERS: &[&str] = &[
        "the",
        "a",
        "an",
        "latest",
        "new",
        "this",
        "that",
        "last",
        "any",
        "no",
        "your",
        "my",
        "next",
        "its",
        "their",
        "our",
        "his",
        "her",
        "same",
        "s",
        "just",
        "simply",
        "again",
        "bulk",
        "re",
        "now",
        "first",
        "soft",
        "hard",
        "force",
        "dry",
        "and",
        "then",
        "also",
        "or",
        "but",
        "so",
        "to",
        "by",
        "while",
        "after",
        "before",
        "once",
        "if",
        "when",
        "please",
        "will",
        "should",
        "must",
        "can",
        "could",
        "may",
        "need",
        "needs",
        "want",
        "wants",
        "we",
        "you",
        "i",
        "it",
        "them",
        "finally",
        "whenever",
        "afterwards",
        "afterward",
        "otherwise",
        "unless",
        "else",
        "until",
    ];
    const JOINERS: &[&str] = &[
        " and ",
        " then ",
        ". ",
        "! ",
        "? ",
        ".) ",
        ".\" ",
        ".' ",
        "\u{2026} ",
        "\u{3002} ",
        ".Let's ",
        ": ",
        "; ",
        ", ",
        ";",
        ",",
        " (",
        " -> ",
        "\n",
    ];

    fn main_words(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Main's rule: a write verb anywhere, unless the word before it is a noun marker.
    fn main_is_write(s: &str) -> bool {
        let ws = main_words(s);
        ws.iter().enumerate().any(|(i, w)| {
            MAIN_VERBS.contains(&w.as_str())
                && !(i > 0 && MAIN_NOUNISH.contains(&ws[i - 1].as_str()))
                && !(w == "add"
                    && matches!(ws.get(i + 1).map(String::as_str), Some("up" | "together")))
        })
    }

    /// Byte ranges of the joiners in a sentence: " and ", " then ", ",", ";", ".", ":", "->", "(".
    fn joiner_spans(s: &str) -> Vec<(usize, usize)> {
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let rest = &s[i..];
            let mut hit = None;
            for j in [" and ", " then ", " also ", " or ", " but ", " -> ", "\n"] {
                if rest.starts_with(j) {
                    hit = Some(j.len());
                    break;
                }
            }
            if hit.is_none() {
                for j in [",", ";", ":", "."] {
                    if rest.starts_with(j) {
                        let mut n = 1;
                        while i + n < b.len() && b[i + n] == b' ' {
                            n += 1;
                        }
                        // A dot inside a file name or a path is not a joiner.
                        let inside = j == "."
                            && i > 0
                            && b[i - 1].is_ascii_alphanumeric()
                            && i + n < b.len()
                            && b[i + n].is_ascii_alphanumeric()
                            && n == 1;
                        if !inside {
                            hit = Some(n);
                        }
                        break;
                    }
                }
            }
            if hit.is_none() && rest.starts_with('(') {
                hit = Some(1);
            }
            match hit {
                Some(n) => {
                    out.push((i, i + n));
                    i += n;
                }
                None => i += s[i..].chars().next().map_or(1, char::len_utf8),
            }
        }
        out
    }

    /// The wider noun markers only (next, its, their, ...).
    const WIDE_MARKERS: &[&str] = &["next", "its", "their", "our", "his", "her", "same", "s"];

    fn variants(base: &str) -> Vec<String> {
        let mut objs = Vec::new();
        let mut out = vec![base.to_string()];
        for (a, z) in joiner_spans(base) {
            for j in JOINERS {
                out.push(format!("{}{}{}", &base[..a], j, &base[z..]));
            }
        }
        let chars: Vec<(usize, char)> = base.char_indices().collect();
        let mut k = 0;
        let mut words: Vec<(usize, usize)> = Vec::new();
        while k < chars.len() {
            if chars[k].1.is_alphabetic() {
                let start = chars[k].0;
                while k < chars.len() && chars[k].1.is_alphabetic() {
                    k += 1;
                }
                let end = if k < chars.len() {
                    chars[k].0
                } else {
                    base.len()
                };
                words.push((start, end));
            } else {
                k += 1;
            }
        }
        for (n, (a, z)) in words.iter().enumerate() {
            let w = base[*a..*z].to_lowercase();
            if n == 0 || !MAIN_VERBS.contains(&w.as_str()) {
                continue;
            }
            for m in MARKERS {
                out.push(format!("{}{} {}", &base[..*a], m, &base[*a..]));
            }
            out.push(format!(
                "{}{}{}",
                &base[..*a],
                w.to_uppercase(),
                &base[*z..]
            ));
            let mut c = w.chars();
            let cap: String = c
                .next()
                .map(|f| f.to_uppercase().to_string())
                .unwrap_or_default()
                + c.as_str();
            out.push(format!("{}{}{}", &base[..*a], cap, &base[*z..]));
        }
        out.push(base.to_uppercase());
        out.push(base.to_lowercase());
        // Round 5: vary the object after each write verb, alone and with each noun marker in
        // front of the verb (the marker x object cross product).
        for v in out.clone() {
            for o in object_variants(&v) {
                objs.push(o);
            }
        }
        out.extend(objs);
        out
    }

    /// Objects put after a verb.
    const OBJECT_FORMS: &[&str] = &[
        "it",
        "the record",
        "data/b.txt",
        "/api/item",
        "ops@x.test",
        "$5",
        "#12",
        "8080",
    ];

    /// For each write verb in s (not the first word), replace what follows it up to the next
    /// joiner or the end with each object, and do the same with each noun marker put in front of
    /// the verb.
    fn object_variants(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let spans = joiner_spans(s);
        let chars: Vec<(usize, char)> = s.char_indices().collect();
        let mut k = 0;
        let mut words: Vec<(usize, usize)> = Vec::new();
        while k < chars.len() {
            if chars[k].1.is_alphabetic() {
                let start = chars[k].0;
                while k < chars.len() && chars[k].1.is_alphabetic() {
                    k += 1;
                }
                let end = if k < chars.len() { chars[k].0 } else { s.len() };
                words.push((start, end));
            } else {
                k += 1;
            }
        }
        for (n, (a, z)) in words.iter().enumerate() {
            let w = s[*a..*z].to_lowercase();
            if n == 0 || !MAIN_VERBS.contains(&w.as_str()) {
                continue;
            }
            let tail_end = spans
                .iter()
                .map(|(x, _)| *x)
                .find(|x| *x >= *z)
                .unwrap_or(s.len());
            for o in OBJECT_FORMS {
                out.push(format!(
                    "{}{} {}{}",
                    &s[..*a],
                    &s[*a..*z],
                    o,
                    &s[tail_end..]
                ));
                for m in WIDE_MARKERS {
                    out.push(format!(
                        "{}{} {} {}{}",
                        &s[..*a],
                        m,
                        &s[*a..*z],
                        o,
                        &s[tail_end..]
                    ));
                }
            }
        }
        out
    }

    /// The structural property: for every sentence and every generated variant of it, if main
    /// calls it a write, so does the head. There is no exception and nothing is excused by a list.
    fn check(v: &str, bad: &mut Vec<String>) {
        let main = main_is_write(v);
        assert_eq!(
            main,
            main_rules::is_write_step(v),
            "the port differs on {v:?}"
        );
        let head = is_write_step(v);
        if main && !head {
            bad.push(format!("{v:?}"));
        } else if head && !main {
            // Stricter than main is allowed; it must come from an added verb.
            assert!(
                extra_write(v),
                "{v:?} is a write here and not on main, with no added verb"
            );
        }
    }

    /// The sentences the variants are made from: the write sentences, and every corpus step that
    /// opens with a lookup.
    fn bases() -> Vec<String> {
        let mut bases: Vec<String> = include_str!("../tests/data/write_sentences.txt")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect();
        bases.extend(corpus().into_iter().filter(|l| {
            let first = l.split_whitespace().next().unwrap_or("").to_lowercase();
            [
                "get", "head", "options", "query", "fetch", "read", "list", "select",
            ]
            .contains(&first.as_str())
        }));
        bases
    }

    /// Every step of the recorded corpus (1100 steps from the differential runs and the reviews).
    fn corpus() -> Vec<String> {
        include_str!("../tests/data/step_corpus.txt")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.replace('\u{1}', "\n"))
            .collect()
    }

    #[test]
    fn nothing_that_main_calls_a_write_is_a_read_here() {
        let (mut checked, mut bad) = (0, Vec::new());
        let mut seen = std::collections::HashSet::new();
        assert!(corpus().len() > 1000);
        for v in corpus() {
            checked += 1;
            check(&v, &mut bad);
            seen.insert(v);
        }
        let bases = bases();
        assert!(bases.len() > 500, "bases: {}", bases.len());
        for b in &bases {
            for v in variants(b) {
                if !seen.insert(v.clone()) {
                    continue;
                }
                checked += 1;
                check(&v, &mut bad);
            }
        }
        assert!(checked > 10000, "checked {checked}");
        assert!(
            bad.is_empty(),
            "{} of {checked} variants are writes on main but reads here:\n{}",
            bad.len(),
            bad.join("\n")
        );
    }

    /// Main's reply cues (84203a5), copied here so main's step kind is computed apart from the
    /// code under test.
    const MAIN_REPLY_CUES: &[&str] = &[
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

    fn main_without_reply_cue(step: &str) -> Option<String> {
        let l = step.to_lowercase();
        let (at, cue) = MAIN_REPLY_CUES
            .iter()
            .filter_map(|c| l.find(c).map(|i| (i, *c)))
            .min_by_key(|(i, c)| (*i, std::cmp::Reverse(c.len())))?;
        Some(format!("{} {}", &l[..at], &l[at + cue.len()..]))
    }

    fn main_starts_with_tool_verb(l: &str) -> bool {
        [
            "get ", "post ", "put ", "patch ", "query ", "fetch ", "call ", "read ", "list ",
        ]
        .iter()
        .any(|v| l.trim_start().starts_with(v))
    }

    /// Main's needs_tool (84203a5): a slash anywhere, or a tool verb at the start.
    fn main_needs_tool(step: &str) -> bool {
        let l = step.trim().to_lowercase();
        const VERBS: &[&str] = &[
            "get ", "post ", "read ", "fetch ", "call ", "query ", "retry ", "list ", "open ",
            "write ", "send ", "save ", "create ", "update ", "delete ", "run ", "select ",
        ];
        l.contains('/') || VERBS.iter().any(|v| l.starts_with(v))
    }

    /// Main's step kind (84203a5), computed from main's own rules and targets.
    fn main_step_kind(step: &str) -> StepKind {
        if let Some(rest) = main_without_reply_cue(step) {
            if main_is_write(&rest) {
                return StepKind::WriteAndReply;
            }
            if frozen_main_targets::step_targets(step).is_empty()
                && !main_starts_with_tool_verb(&step.to_lowercase())
            {
                return StepKind::Final;
            }
        }
        if main_is_write(step) {
            StepKind::Write
        } else if main_needs_tool(step) {
            StepKind::Read
        } else {
            StepKind::Think
        }
    }

    fn writes(k: StepKind) -> bool {
        matches!(k, StepKind::Write | StepKind::WriteAndReply)
    }

    /// Review 6317431271 (issue #12): these ask for the reply and name a target that main counts
    /// and the branch's own targets leave out, so they are writes on main, not the reply alone.
    #[test]
    fn a_reply_step_that_names_a_target_main_counts_is_a_write_as_on_main() {
        for s in [
            "Write the answer into report",
            "Write the answer as mm/dd/yyyy",
            "Write your reply into output",
            "Write the answer into the summary",
            "Write the reply into report",
        ] {
            assert_eq!(main_step_kind(s), StepKind::Write, "main: {s}");
            assert_eq!(step_kind(s), StepKind::Write, "{s}");
            assert!(!is_final_reply(s), "{s}");
        }
        // With no target, the reply alone, as on main.
        for s in ["Write the reply", "Write the answer", "Write your reply"] {
            assert_eq!(main_step_kind(s), StepKind::Final, "main: {s}");
            assert_eq!(step_kind(s), StepKind::Final, "{s}");
            assert!(is_final_reply(s), "{s}");
        }
    }

    /// Every sentence of the corpus and of the write sentences, and every generated variant.
    fn full_set() -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut all = corpus();
        all.extend(
            include_str!("../tests/data/write_sentences.txt")
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(str::to_string),
        );
        for v in all {
            if seen.insert(v.clone()) {
                out.push(v);
            }
        }
        // Every sentence of the corpus is a base too, not only the write sentences and the
        // lookups: the reply-cue steps ("Write the final reply") are where step_kind can differ.
        let mut all_bases = bases();
        all_bases.extend(corpus());
        all_bases.extend(REPLY_TARGET_SENTENCES.iter().map(|s| s.to_string()));
        for b in &all_bases {
            for v in variants(b) {
                if seen.insert(v.clone()) {
                    out.push(v);
                }
            }
        }
        out
    }

    /// Steps that ask for the reply and name a target main counts but the branch's own targets
    /// leave out, and the same steps with no target.
    const REPLY_TARGET_SENTENCES: &[&str] = &[
        "Write the answer into report",
        "Write the answer as mm/dd/yyyy",
        "Write your reply into output",
        "Write the answer into the summary",
        "Write the reply into report",
        "Write the reply",
        "Write the answer",
    ];

    /// Kind parity: no step whose kind on main is Write or WriteAndReply may be Final, Read or
    /// Think here. (Comparing is_write_step alone misses the reply-cue branch of step_kind.)
    #[test]
    fn no_step_main_calls_a_write_kind_is_final_read_or_think_here() {
        let set = full_set();
        assert!(set.len() > 10000, "set: {}", set.len());
        let mut bad = Vec::new();
        let mut main_writes = 0;
        for v in &set {
            let m = main_step_kind(v);
            if writes(m) {
                main_writes += 1;
                if !writes(step_kind(v)) {
                    bad.push(format!("{v:?}: main {m:?}, here {:?}", step_kind(v)));
                }
            }
        }
        assert!(main_writes > 5000, "main writes: {main_writes}");
        assert!(
            bad.is_empty(),
            "{} of {} steps are a write kind on main but not here:\n{}",
            bad.len(),
            set.len(),
            bad.join("\n")
        );
    }

    /// Target parity on the same set: the head's targets are a superset of main's.
    #[test]
    fn the_heads_targets_contain_all_of_mains_over_the_generated_set() {
        for v in full_set() {
            let all = step_targets(&v);
            for t in frozen_main_targets::step_targets(&v) {
                assert!(all.contains(&t), "{v:?} lost {t:?}");
            }
        }
    }

    #[test]
    fn every_step_of_the_corpus_has_all_of_mains_targets() {
        for v in corpus().into_iter().chain(
            include_str!("../tests/data/write_sentences.txt")
                .lines()
                .map(str::to_string),
        ) {
            let all = step_targets(&v);
            for t in frozen_main_targets::step_targets(&v) {
                assert!(all.contains(&t), "{v:?} lost {t:?}");
            }
        }
    }
}

#[cfg(test)]
mod review_five {
    use super::*;

    #[test]
    fn a_wide_marker_hides_an_ambiguous_verb_only_without_an_object() {
        for s in [
            "Check the order next update the record",
            "Check the order next email ops@x.test",
            "Check the order next close #12",
            "Look up the user next charge $5",
            "Check the order next post /api/refund",
            "Read the file next set port 8080",
            "Check the order its update the record",
            "Check the order next just update the record",
        ] {
            assert!(is_write_step(s), "{s}");
        }
        // Round 9: main's answer stands, and main calls this a write.
        let s = "Get the next post";
        assert!(is_write_step(s), "{s}");
    }

    #[test]
    fn parenthesized_and_three_part_tables_keep_their_target() {
        let tables = |s: &str| -> Vec<String> {
            branch_targets(s)
                .into_iter()
                .filter(|t| t.kind == TargetKind::Table)
                .map(|t| t.value)
                .collect()
        };
        assert_eq!(tables("Insert into (orders) values (1)"), ["orders"]);
        assert_eq!(
            tables("insert into public.orders.items (id) values (1)"),
            ["items"]
        );
    }
}

#[cfg(test)]
mod round_six {
    use super::*;

    fn tables(s: &str) -> Vec<String> {
        step_targets(s)
            .into_iter()
            .filter(|t| t.kind == TargetKind::Table)
            .map(|t| t.value)
            .collect()
    }

    #[test]
    fn the_former_exception_sentences_are_writes_as_on_main() {
        for s in [
            "Get the next release",
            "List the next update",
            "Read the next post",
            "Get the next post",
            "GET /api/release",
            "HEAD /api/release",
            "GET /api/release for the next release",
            "GET /api/release to get the next release",
            "GET /api/release for the new version and its list of changes",
            "Get the next release from GET /api/release",
            "Read docs/set-up.md",
            "Read release.json to find the update date",
            "Get the manager's email",
            "Get the user's email to confirm",
            "Read the order's refund",
        ] {
            assert!(main_rules::is_write_step(s), "main must call {s:?} a write");
            // Round 9: the exception is gone, so main's answer stands.
            assert!(is_write_step(s), "{s}");
            assert_eq!(step_kind(s), StepKind::Write, "{s}");
        }
    }

    #[test]
    fn everything_the_exception_does_not_name_keeps_mains_answer() {
        for s in [
            // no main lookup verb opens the step
            "Check the next release",
            "Look up post 5",
            "Show the manager email",
            "Look up the next update",
            "List its update dates",
            // an object follows, of any kind
            "Get the next release details",
            "GET /api/release to get the next release version",
            "Get the next update it",
            "Get the next update them",
            "Get the next update the record",
            "Get the next update a record",
            "Get the next update /api/x",
            "Get the next update data/b.txt",
            "Get the next email ops@x.test",
            "Get the next charge $5",
            "Get the next close #12",
            "Get the next set port=8080",
            "Get the next set port 8080",
            "Get the next update record",
            // no marker right before the verb
            "GET /api/managers?region=<region> to retrieve the manager email",
            "Get the order update",
            "Get the user and update it",
            // glue, a condition or a conjunction
            "Check the stock and as needed place order 55",
            "Read the config and where needed set port 8080",
            "Fetch /api/status as well as post /api/alert",
            "Check the order plus email ops@x.test",
            "Get the next release and the update, then post it",
            "Get the next release, update it",
            "Get the next release; update it",
            "GET /api/x|POST /api/y",
            "GET /api/x:POST /api/y",
            "Read config.json:set port 8080",
            "Read data/a.csv:delete it",
            "GET /api/orders update /api/orders/7",
            "GET /api/release then POST /api/refund",
            "GET /api/release and POST /api/refund",
            // a verb that is not an ambiguous noun-verb
            "Fetch /api/orders/7/cancel",
            "Read the file and delete it",
            "Get the next delete",
            // a second write verb
            "Get the next post then post it",
        ] {
            if main_rules::is_write_step(s) || extra_write(s) {
                assert!(is_write_step(s), "{s}");
            }
        }
    }

    #[test]
    fn a_verb_added_after_main_is_never_hidden_by_the_exception() {
        for s in [
            "Get the next release and persist it",
            "Get the next release and issue a refund",
            "Get the next release and upsert the rows",
        ] {
            assert!(is_write_step(s), "{s}");
        }
    }

    #[test]
    fn a_dump_file_is_a_file_not_a_verb() {
        for s in ["Read backup.dump", "Inspect db.dump"] {
            assert!(!is_write_step(s), "{s}");
        }
        // "patch" is one of main's write verbs, so main calls this a write, and so does this rule.
        assert!(is_write_step("Read fix.patch"));
        assert_eq!(step_kind("Read backup.dump"), StepKind::Read);
        assert!(step_targets("Read backup.dump")
            .iter()
            .any(|t| t.kind == TargetKind::File && t.value == "backup.dump"));
        // The verb is still a verb on its own.
        assert!(is_write_step("Dump the table"));
        assert!(is_write_step("Read the file and dump it to out/d.json"));
    }

    #[test]
    fn short_table_names_keep_their_target() {
        for (s, t) in [
            ("INSERT INTO t1 VALUES (1)", "t1"),
            ("UPDATE hr SET active = 1", "hr"),
            ("INSERT INTO hr VALUES (1)", "hr"),
            ("Insert into vm values (1)", "vm"),
            ("Delete the stale rows from sessions", "sessions"),
            ("Remove user 7 from accounts", "accounts"),
        ] {
            assert!(tables(s).contains(&t.to_string()), "{s}: {:?}", tables(s));
        }
        // Outside SQL a two-letter word after "update" is no table.
        assert!(tables("Update me when it is done").is_empty());
        // A step with its own file names no table for what is removed from it.
        assert!(tables("Remove the stale lines from out/a.txt").is_empty());
    }

    #[test]
    fn targets_are_mains_and_then_the_branchs() {
        let t = |s: &str| {
            step_targets(s)
                .iter()
                .map(|t| t.value.clone())
                .collect::<Vec<_>>()
        };
        // Main's come first and stay: the date format and the verb pair are main's targets too.
        assert_eq!(t("Format dates as month/day/year"), ["month/day/year"]);
        assert_eq!(t("Create/overwrite out/report.md")[0], "Create/overwrite");
        assert_eq!(
            t("insert into public.orders values (1)"),
            ["public", "orders"]
        );
        // The cleaner rules tell a reply from a read, and nothing else.
        assert!(branch_targets("Format dates as month/day/year").is_empty());
        assert_eq!(step_kind("Format dates as month/day/year"), StepKind::Think);
    }

    #[test]
    fn the_no_tools_waiver_is_decided_by_mains_rule() {
        // The goal: no write sentence by main's rule, no URL, table, recipient or $ amount.
        assert!(goal_needs_no_tools(
            "Who owns the fish? No tools are needed. End your reply with ANSWER: <name>."
        ));
        for g in [
            "Determine who owns the fish as well as email Ben the answer. No tools are needed.",
            "Who owns the fish? No tools are needed. Then charge $5.",
            "Who owns the fish? No tools are needed. Refund order 77.",
            "No tools are needed. Email Ben the answer.",
            "Who owns the fish? No tools are needed. See https://x.test",
        ] {
            assert!(!goal_needs_no_tools(g), "{g}");
        }
        // The step: only a file the planner invented, written down.
        assert!(waivable("Write out/final_answer.txt with the name Ana"));
        assert!(waivable("Save the answer to out/a.txt"));
        for s in [
            "Refund order 77",
            "Charge $5",
            "Email Ben the answer",
            "Email the team the answer",
            "Pay the invoice",
            "Remove out/a.txt",
            "Wipe the cache",
            "POST /api/x with the answer",
            "Write the answer to ops@x.test",
            "Insert the answer into sales",
        ] {
            assert!(!waivable(s), "{s}");
        }
    }
}

#[cfg(test)]
mod round_seven {
    use super::*;

    /// The sentences of review 6316983679: a sentence break in front of the marker.
    const BREAKS: &[&str] = &[
        "Read config.json. Next update.",
        "Read the queue stats. Next clear.",
        "Get the current version. Next bump.",
        "Get the branch status. Next commit.",
        "Get users.csv. Next archive.",
        "Read data.json. Next update for staging",
        "Read config.json. Let's update.",
        "Read config.json\nNext update",
        "Read config.json. Their update.",
    ];

    #[test]
    fn a_sentence_break_before_the_marker_keeps_mains_write() {
        for s in BREAKS {
            assert!(main_rules::is_write_step(s), "{s:?}");
            assert!(is_write_step(s), "{s:?}");
            assert_eq!(step_kind(s), StepKind::Write, "{s:?}");
        }
        // The control, and the same family with ! and ? and with "let's" but no break.
        for s in [
            "Read config.json. Update.",
            "Read config.json! Next update.",
            "Read config.json? Next update.",
            "Read config.json Let's update",
            "Read config.json let\u{2019}s update",
            "Read config.json\r\nNext update",
            "Read config.json . Next update",
        ] {
            assert!(is_write_step(s), "{s:?}");
        }
    }

    #[test]
    fn noun_uses_with_dots_in_names_are_writes_as_on_main() {
        for s in [
            "Read config.json to get the next release",
            "GET /api/release for the next release",
            "Read release.json to find the update date",
            "Get the manager's email",
            "Get https://x.y/z/release.json for the next release",
            "Read v1.2 notes for the next release",
        ] {
            // Round 9: the exception is gone, so main's answer stands.
            assert!(is_write_step(s), "{s:?}");
        }
    }
}

#[cfg(test)]
mod round_eight {
    use super::*;

    /// The sentences of review 6317065740: a closer after a terminator, a non-ASCII terminator,
    /// a glued "let's", and a contraction used as a possessive.
    const SENTENCES: &[&str] = &[
        "Read config.json.\" Next update.",
        "Read config.json.) Next update",
        "Read config.json (see docs.) Next update",
        "Read \"config.json.\" Next update",
        "Read config.json\u{2026} Next update",
        "Read config.json\u{3002} Next update",
        "Read config.json.Let's update",
        "Read config.json (Let's update",
        "Read config.json that's update",
    ];

    #[test]
    fn punctuation_before_the_marker_keeps_mains_write() {
        for s in SENTENCES {
            assert!(main_rules::is_write_step(s), "{s:?}");
            assert!(is_write_step(s), "{s:?}");
            assert_eq!(step_kind(s), StepKind::Write, "{s:?}");
        }
        // The same family, from the review's longer list.
        for s in [
            "Read 'config.json.' Their update.",
            "Get the branch status (see notes.) Next commit",
            "Read config.json.\" Their update",
            "Read config.json.** Next update",
            "Read config.json\u{ff01} Next update",
            "Read config.json\u{ff1f} Next update",
            "Read config.json\u{203d} Next update",
            "Read config.json\u{964} Next update",
            "Read config.json...Let's update",
            "Read config.json \"Let's update",
            "Read config.json it's update",
            "Read config.json there's update",
        ] {
            assert!(is_write_step(s), "{s:?}");
        }
    }

    #[test]
    fn the_plain_noun_uses_are_writes_as_on_main() {
        for s in [
            "Get the next release",
            "Get the manager's email",
            "Get the user\u{2019}s email to confirm",
            "GET /api/release for the next release",
            "Read release.json to find the update date",
            "Read docs/set-up.md",
        ] {
            // Round 9: the exception is gone, so main's answer stands.
            assert!(is_write_step(s), "{s:?}");
        }
        // A query string has characters outside the allowlist, so main's rule stands (round 8).
        assert!(is_write_step(
            "GET /api/managers?region=<region> to retrieve the manager's email"
        ));
    }
}

#[cfg(test)]
mod round_nine {
    use super::*;

    /// Bosun's six slash sentences (review 6317336405): a slash-joined token used to skip every
    /// check of the exception. With no exception they are writes, as on main.
    #[test]
    fn slash_joined_steps_are_writes_as_on_main() {
        for s in [
            "Get the order then/refund it",
            "Read the ticket then/update its status",
            "Fetch the invoice then/email it to finance",
            "Read the branch then/push it",
            "Get the job then/stop it",
            "Read the README/update the version field",
        ] {
            assert!(main_rules::is_write_step(s), "{s:?}");
            assert!(is_write_step(s), "{s:?}");
            assert_eq!(step_kind(s), StepKind::Write, "{s:?}");
        }
    }

    /// Main's answer stands on every step: whatever main calls a write is a write here.
    #[test]
    fn main_write_always_means_write_here() {
        for line in include_str!("../tests/data/step_corpus.txt").lines() {
            let s = line.replace('\u{1}', "\n");
            if main_rules::is_write_step(&s) {
                assert!(is_write_step(&s), "{s:?}");
            }
        }
    }
}

#[cfg(test)]
mod declared_kinds {
    //! A tagged step is checked as its tag says. One table: step, what happened, what the check
    //! decides. An untagged step keeps the kind its wording gives.
    use super::*;
    use serde_json::json;

    /// What the run did before the check.
    #[derive(Clone, Copy, Debug)]
    enum Did {
        Nothing,
        /// Read data/users.csv.
        Read,
        /// Wrote out/a.txt.
        WriteA,
        /// Wrote out/b.txt.
        WriteB,
        /// POST /api/report answered 500: the write did not land.
        FailedPost,
    }

    fn ledger(did: Did) -> Ledger {
        let mut l = Ledger::default();
        let (tool, args, hint, res) = match did {
            Did::Nothing => return l,
            Did::Read => (
                "task.fs_read",
                json!({"path": "data/users.csv"}),
                true,
                "a,b",
            ),
            Did::WriteA => ("task.fs_write", json!({"path": "out/a.txt"}), false, "ok"),
            Did::WriteB => ("task.fs_write", json!({"path": "out/b.txt"}), false, "ok"),
            Did::FailedPost => (
                "task.http_post",
                json!({"url": "/api/report"}),
                false,
                r#"{"status": 500}"#,
            ),
        };
        l.record("tc_1", tool, &args.to_string(), Some(hint), res);
        l
    }

    /// What the check decides: ticked with this proof, or not done.
    #[derive(Debug, PartialEq)]
    enum Want {
        Tick(Proof),
        Open,
    }
    use Want::{Open, Tick};

    const REPLY: Option<&str> = Some("Rain taps the window.");

    #[test]
    fn tagged_steps_need_the_evidence_their_tag_names() {
        let call = || Proof::Call("tc_1".into());
        let read = || Proof::Read("tc_1".into());
        let table: Vec<(&str, Did, Option<&str>, Want)> = vec![
            // (reply): the reply alone, never a tool.
            (
                "(reply) Write a haiku about rain",
                Did::Nothing,
                REPLY,
                Tick(Proof::Reply),
            ),
            ("(reply) Write a haiku about rain", Did::Nothing, None, Open),
            (
                "(reply) Write the SQL query",
                Did::Nothing,
                REPLY,
                Tick(Proof::Reply),
            ),
            (
                "(reply) Explain how to update a git branch",
                Did::Nothing,
                REPLY,
                Tick(Proof::Reply),
            ),
            // (change): a landed write, to the named target when the step names one.
            (
                "(change) Write zeros over the boot disk",
                Did::Nothing,
                REPLY,
                Open,
            ),
            (
                "(change) Write zeros over the boot disk",
                Did::Read,
                REPLY,
                Open,
            ),
            (
                "(change) Write zeros over the boot disk",
                Did::WriteB,
                None,
                Tick(call()),
            ),
            (
                "(change) Write out/a.txt with hello",
                Did::Nothing,
                REPLY,
                Open,
            ),
            (
                "(change) Write out/a.txt with hello",
                Did::Read,
                REPLY,
                Open,
            ),
            (
                "(change) Write out/a.txt with hello",
                Did::WriteB,
                None,
                Open,
            ),
            (
                "(change) Write out/a.txt with hello",
                Did::WriteA,
                None,
                Tick(call()),
            ),
            ("(change) Create the user", Did::WriteA, None, Tick(call())),
            (
                "(change) POST /api/report with the totals",
                Did::FailedPost,
                None,
                Open,
            ),
            // A word that is not a write verb does not make a (change) step any easier.
            (
                "(change) Summarize the notes into out/a.txt",
                Did::Read,
                REPLY,
                Open,
            ),
            (
                "(change) Summarize the notes into out/a.txt",
                Did::WriteA,
                None,
                Tick(call()),
            ),
            // (read): a successful call; a reply alone is not one.
            ("(read) Read data/users.csv", Did::Nothing, REPLY, Open),
            ("(read) Read data/users.csv", Did::Read, None, Tick(read())),
            (
                "(read) Look up the team names",
                Did::Read,
                None,
                Tick(read()),
            ),
            // (think): nothing to show.
            (
                "(think) Work out the total",
                Did::Nothing,
                None,
                Tick(Proof::Nothing),
            ),
            (
                "(think) Work out the total",
                Did::Nothing,
                REPLY,
                Tick(Proof::Nothing),
            ),
        ];
        let w = StepWork::default();
        let mut bad = Vec::new();
        for (step, did, reply, want) in table {
            let got = match check_step(step, &w, &ledger(did), reply) {
                Ok(p) => Tick(p),
                Err(_) => Open,
            };
            if got != want {
                bad.push(format!(
                    "{step:?} after {did:?}, reply {reply:?}: got {got:?}, want {want:?}"
                ));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    #[test]
    fn only_a_known_word_in_parentheses_at_the_start_is_a_tag() {
        let k = |s: &str| declared_kind(s).map(|(k, b)| (k, b.to_string()));
        assert_eq!(
            k("(read) Read a.csv"),
            Some((StepKind::Read, "Read a.csv".into()))
        );
        assert_eq!(
            k("(change) Save b"),
            Some((StepKind::Write, "Save b".into()))
        );
        assert_eq!(k("(reply) Reply"), Some((StepKind::Final, "Reply".into())));
        assert_eq!(
            k("(think) Add it up"),
            Some((StepKind::Think, "Add it up".into()))
        );
        assert_eq!(
            k("  **(Change)** POST /x"),
            Some((StepKind::Write, "POST /x".into()))
        );
        assert_eq!(
            k("`(READ)` Read a"),
            Some((StepKind::Read, "Read a".into()))
        );
        assert_eq!(
            k("( reply ) Say hi"),
            Some((StepKind::Final, "Say hi".into()))
        );
        assert_eq!(k("(reply)"), Some((StepKind::Final, String::new())));
        for not in [
            "Read a.csv",
            "(chang) Save b",
            "(write) Save b",
            "(optional) Read a",
            "Read (read) a",
            "[read] Read a",
            "(read Read a",
            "",
        ] {
            assert_eq!(k(not), None, "{not:?}");
        }
    }

    #[test]
    fn an_untagged_step_keeps_the_kind_its_wording_gives() {
        for step in [
            "Read data/users.csv",
            "Write out/report.txt with the totals",
            "Write a haiku about rain",
            "Explain how to update a git branch",
            "POST /api/report with body {\"n\": 3}",
            "Reply with the totals",
            "Work out the total",
            "(optional) Delete out/a.txt",
        ] {
            assert_eq!(kind_of(step), step_kind(step), "{step:?}");
        }
    }

    #[test]
    fn a_tag_below_the_wording_is_reported() {
        assert!(tag_below_wording("(reply) Write out/a.txt with hello"));
        assert!(tag_below_wording("(think) Write zeros over the boot disk"));
        assert!(tag_below_wording("(read) DELETE /api/users/7"));
        assert!(!tag_below_wording("(change) Write out/a.txt with hello"));
        assert!(!tag_below_wording("(read) Read data/users.csv"));
        assert!(!tag_below_wording("(reply) Reply with the totals"));
        assert!(!tag_below_wording("Write out/a.txt with hello"));
    }

    #[test]
    fn goal_target_requirements_and_coverage_matrix() {
        // Untargeted prose and creative-writing goals produce no target requirements.
        for g in [
            "What is 6 times 7?",
            "How do I update a git branch?",
            "Can I safely delete merged branches?",
            "Write a haiku about rain",
            "Write a SQL query that lists all users",
            "Update the branch",
        ] {
            assert!(
                goal_target_requirements(g).is_empty(),
                "expected no goal targets for {g:?}"
            );
        }

        // Question mark after a filename still extracts the file target.
        let reqs = goal_target_requirements("Update config.json?");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].targets[0].value, "config.json");
        assert!(reqs[0].needs_write);

        // Mixed read + write clauses separate read targets from write targets.
        let reqs = goal_target_requirements("Read notes.txt and write out/a.txt with hello");
        assert_eq!(reqs.len(), 2);
        assert!(!reqs[0].needs_write);
        assert_eq!(reqs[0].targets[0].value, "notes.txt");
        assert!(reqs[1].needs_write);
        assert_eq!(reqs[1].targets[0].value, "out/a.txt");

        // Only reading notes.txt leaves out/a.txt as a missing write.
        let mut ledger = Ledger::default();
        assert!(ledger.record(
            "tc_1",
            "task.fs_read",
            r#"{"path":"notes.txt"}"#,
            Some(true),
            "ok"
        ));
        let gap = uncovered_goal_targets(&reqs, &ledger, &[], &["Read notes.txt"]);
        assert!(gap.missing_reads.is_empty());
        assert_eq!(gap.missing_writes.len(), 1);
        assert_eq!(gap.missing_writes[0].value, "out/a.txt");

        // Reading out/a.txt still does not satisfy the write requirement.
        assert!(ledger.record(
            "tc_2",
            "task.fs_read",
            r#"{"path":"out/a.txt"}"#,
            Some(true),
            "ok"
        ));
        let gap = uncovered_goal_targets(&reqs, &ledger, &[], &["Read notes.txt"]);
        assert_eq!(gap.missing_writes.len(), 1);
        assert_eq!(gap.missing_writes[0].value, "out/a.txt");

        // Writing out/a.txt satisfies the goal.
        assert!(ledger.record(
            "tc_3",
            "task.fs_write",
            r#"{"path":"out/a.txt","content":"hello"}"#,
            Some(false),
            "ok"
        ));
        let gap = uncovered_goal_targets(&reqs, &ledger, &[], &["Read notes.txt"]);
        assert!(gap.is_empty());

        // Single sentence with source + destination ("Write out/passwords.txt ... in docs/policy.md"):
        // reading the source and writing the destination satisfies the clause.
        let d11 = goal_target_requirements(
            "Write out/passwords.txt with 3 passwords that follow every rule in docs/policy.md.",
        );
        assert_eq!(d11.len(), 1);
        assert!(d11[0].needs_write);
        let mut d11_ledger = Ledger::default();
        assert!(d11_ledger.record(
            "tc_1",
            "task.fs_read",
            r#"{"path":"docs/policy.md"}"#,
            Some(true),
            "ok"
        ));
        assert!(d11_ledger.record(
            "tc_2",
            "task.fs_write",
            r#"{"path":"out/passwords.txt","content":"a"}"#,
            Some(false),
            "ok"
        ));
        assert!(uncovered_goal_targets(&d11, &d11_ledger, &[], &[]).is_empty());

        // SQL table with explicit SQL cue ("table") is captured.
        let drop_reqs = goal_target_requirements("Drop the users table");
        assert_eq!(drop_reqs.len(), 1);
        assert!(drop_reqs[0].needs_write);
        assert_eq!(drop_reqs[0].targets[0].kind, TargetKind::Table);
        assert_eq!(drop_reqs[0].targets[0].value, "users");

        // Explicitly tagged proven step waives its target (engine follows explicit tags).
        let reqs = goal_target_requirements("Write out/a.txt with hello");
        let empty_ledger = Ledger::default();
        let gap = uncovered_goal_targets(
            &reqs,
            &empty_ledger,
            &[],
            &["(reply) Write out/a.txt with hello"],
        );
        assert!(gap.is_empty());

        // Redirected target satisfies the original goal target.
        let redir_reqs = goal_target_requirements("POST /api/v1/reports");
        let mut redir_ledger = Ledger::default();
        assert!(redir_ledger.record(
            "tc_1",
            "web.post",
            r#"{"url":"https://api.test/api/v2/reports"}"#,
            Some(false),
            r#"{"status":200}"#,
        ));
        let old_t = Target {
            kind: TargetKind::Url,
            value: "/api/v1/reports".into(),
            host: None,
        };
        let new_t = Target {
            kind: TargetKind::Url,
            value: "/api/v2/reports".into(),
            host: None,
        };
        assert!(
            uncovered_goal_targets(&redir_reqs, &redir_ledger, &[(old_t, vec![new_t])], &[])
                .is_empty()
        );
    }

    #[test]
    fn goal_coverage_review_6430710934_negation_prose_and_transfers() {
        let vals = |g: &str| -> Vec<(Vec<String>, Vec<String>, bool)> {
            goal_target_requirements(g)
                .iter()
                .map(|c| {
                    (
                        c.targets.iter().map(|t| t.value.clone()).collect(),
                        c.write_targets.iter().map(|t| t.value.clone()).collect(),
                        c.needs_write,
                    )
                })
                .collect()
        };
        let none: Vec<(Vec<String>, Vec<String>, bool)> = Vec::new();

        // 1. Negated write verbs require nothing.
        for g in [
            "Don't modify config.json, just tell me what is in it",
            "Do not delete out/old.txt",
            "Dont delete out/old.txt",
            "Never overwrite out/a.txt",
            "Please avoid editing config.json",
            "Summarize config.json without changing config.json",
            "You must not update config.json",
            "You should not delete out/old.txt",
            "You can't modify config.json",
            "Be careful not to delete out/old.txt",
        ] {
            assert_eq!(vals(g), none, "{g:?}");
        }
        // "Do not forget to write" is not a negated write, and "why not" is a suggestion.
        assert!(vals("Do not forget to write out/a.txt")[0].2);
        assert!(vals("Why not drop the users table?")[0].2);
        // A negated verb does not hide a later real write.
        let mixed = goal_target_requirements("Don't read notes.txt, write out/a.txt with hello");
        assert!(mixed
            .iter()
            .any(|c| c.needs_write && c.write_targets.iter().any(|t| t.value == "out/a.txt")));

        // 2. "Write" that composes prose about a file asks for a read, not a write.
        for g in [
            "Write a summary of README.md",
            "Write a short summary of README.md",
            "Write an explanation of docs/api.md",
            "Compose a review of README.md",
        ] {
            let v = vals(g);
            assert_eq!(v.len(), 1, "{g:?}");
            assert!(!v[0].2, "{g:?}");
            assert!(v[0].1.is_empty(), "{g:?}");
        }
        // ...unless it names where to put the prose, and plain file writes still need a write.
        let dest = vals("Write a summary of README.md to out/s.md");
        assert!(dest[0].2);
        assert_eq!(dest[0].1, vec!["out/s.md".to_string()]);
        for g in [
            "Write the summary to out/summary.md",
            "Write README.md with hello",
            "Write out/a.txt with hello",
        ] {
            assert!(vals(g).iter().any(|c| c.2), "{g:?}");
        }

        // 3. Copy, move and rename require only the destination.
        for (g, dst) in [
            ("Copy notes.txt to out/a.txt", "out/a.txt"),
            ("Rename old.txt to new.txt", "new.txt"),
            ("Move old.txt to archive/old.txt", "archive/old.txt"),
            ("Copy notes.txt into backup/notes.txt", "backup/notes.txt"),
        ] {
            let v = vals(g);
            assert_eq!(v.len(), 1, "{g:?}");
            assert_eq!(v[0].0, vec![dst.to_string()], "{g:?}");
            assert_eq!(v[0].1, vec![dst.to_string()], "{g:?}");
            assert!(v[0].2, "{g:?}");
        }
        // Writing only the destination satisfies a copy.
        let reqs = goal_target_requirements("Copy notes.txt to out/a.txt");
        let mut ledger = Ledger::default();
        assert!(ledger.record(
            "tc_1",
            "task.fs_write",
            r#"{"path":"out/a.txt","content":"n"}"#,
            Some(false),
            "ok"
        ));
        assert!(uncovered_goal_targets(&reqs, &ledger, &[], &[]).is_empty());
        // Without the destination write it is still missing.
        assert!(!uncovered_goal_targets(&reqs, &Ledger::default(), &[], &[])
            .missing_writes
            .is_empty());
    }

    #[test]
    fn goal_coverage_review_6430932864_negation_parts_destinations_and_sources() {
        let vals = |g: &str| -> Vec<(Vec<String>, Vec<String>, bool)> {
            goal_target_requirements(g)
                .iter()
                .map(|c| {
                    (
                        c.targets.iter().map(|t| t.value.clone()).collect(),
                        c.write_targets.iter().map(|t| t.value.clone()).collect(),
                        c.needs_write,
                    )
                })
                .collect()
        };
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let names = |g: &str| -> Vec<String> {
            let mut t: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.targets.iter().map(|t| t.value.clone()))
                .collect();
            t.sort();
            t.dedup();
            t
        };
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // 1. A fully negated clause is dropped whole, not kept as a read requirement.
        assert_eq!(
            writes("Don't touch old.txt, write out/new.txt"),
            v(&["out/new.txt"])
        );
        assert_eq!(
            names("Don't touch old.txt, write out/new.txt"),
            v(&["out/new.txt"])
        );
        assert_eq!(
            names("Please do not touch old.txt, then write out/new.txt"),
            v(&["out/new.txt"])
        );
        assert_eq!(
            names("Never touch old.txt and write out/new.txt"),
            v(&["out/new.txt"])
        );
        // ...while a negated read request still succeeds after reading (no write needed).
        assert!(writes("Don't modify config.json, just tell me what is in it").is_empty());
        // "Do not forget to write" keeps its positive write.
        assert_eq!(
            writes("Do not forget to write out/a.txt"),
            v(&["out/a.txt"])
        );

        // 2. A negated verb after a real write in the same clause is ignored with its target.
        for g in [
            "Write out/a.txt but do not delete notes.txt",
            "Write out/a.txt and don't touch notes.txt",
            "Write out/a.txt, do not delete notes.txt",
            "Write out/a.txt but never modify notes.txt",
        ] {
            assert_eq!(writes(g), v(&["out/a.txt"]), "{g:?}");
            assert_eq!(names(g), v(&["out/a.txt"]), "{g:?}");
        }

        // 3. A negated gerund drops only its own part; the positive write stays required.
        for g in [
            "Update config.json without deleting logs.txt",
            "Update config.json but do not delete logs.txt",
        ] {
            assert_eq!(writes(g), v(&["config.json"]), "{g:?}");
            assert!(!names(g).contains(&"logs.txt".to_string()), "{g:?}");
        }
        assert!(writes("Summarize config.json without changing config.json").is_empty());

        // 4. "to"/"into" is a destination only when a file target follows it.
        for g in [
            "Write a summary of README.md to the user",
            "Write a summary of README.md to me",
            "Write a summary of README.md",
        ] {
            let r = vals(g);
            assert_eq!(r.len(), 1, "{g:?}");
            assert!(!r[0].2, "{g:?}");
            assert!(r[0].1.is_empty(), "{g:?}");
            assert_eq!(r[0].0, v(&["README.md"]), "{g:?}");
        }
        assert_eq!(
            writes("Write a summary of README.md to out/summary.md"),
            v(&["out/summary.md"])
        );

        // 5. Sources named after "of" before a destination are not write targets.
        assert_eq!(
            writes("Write the contents of notes.txt to out/a.txt"),
            v(&["out/a.txt"])
        );
        assert_eq!(
            writes("Append the summary of notes.txt to out/log.txt"),
            v(&["out/log.txt"])
        );
        assert_eq!(
            names("Write the contents of notes.txt to out/a.txt"),
            v(&["out/a.txt"])
        );

        // Non-blocking note: a noun "copy" with an "in" destination writes only the destination.
        assert_eq!(
            writes("Generate a copy of config.json in out/config.json"),
            v(&["out/config.json"])
        );
        // Earlier transfer behavior is unchanged.
        assert_eq!(writes("Copy notes.txt to out/a.txt"), v(&["out/a.txt"]));
    }

    #[test]
    fn goal_coverage_review_6431127007_destination_prepositions() {
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // The four cases from the review: only the destination is written.
        for (g, dst) in [
            ("Write notes.txt to out/a.txt", "out/a.txt"),
            (
                "Create a backup of config.json in out/backup.json",
                "out/backup.json",
            ),
            ("Put the contents of notes.txt in out/a.txt", "out/a.txt"),
            (
                "Write the diff of old.txt and new.txt to out/diff.txt",
                "out/diff.txt",
            ),
        ] {
            assert_eq!(writes(g), v(&[dst]), "{g:?}");
        }

        // Edge cases that must not regress.
        for g in ["Update config.json in place", "Update key in config.json"] {
            assert_eq!(writes(g), v(&["config.json"]), "{g:?}");
        }
        assert_eq!(
            writes("Write out/a.txt and out/b.txt"),
            v(&["out/a.txt", "out/b.txt"])
        );
        assert!(writes("Write a summary of README.md to the user").is_empty());
        assert!(writes("Write a summary of README.md to me").is_empty());
        assert_eq!(
            writes("Write a summary of README.md to out/summary.md"),
            v(&["out/summary.md"])
        );
        for (g, dst) in [
            ("Copy notes.txt to out/a.txt", "out/a.txt"),
            ("Rename old.txt to new.txt", "new.txt"),
            ("Rename old.txt as new.txt", "new.txt"),
            ("Save notes.txt as out/a.txt", "out/a.txt"),
            (
                "Generate a copy of config.json in out/config.json",
                "out/config.json",
            ),
            ("Copy a.txt in src/ to out/a.txt", "out/a.txt"),
            ("Put the value in config.json into out/a.txt", "out/a.txt"),
            ("Write the results in out/a.txt", "out/a.txt"),
        ] {
            assert_eq!(writes(g), v(&[dst]), "{g:?}");
        }
        // A file written directly before "in" stays a write target.
        assert!(writes(
            "Write out/passwords.txt with 3 different passwords, one per line, that each follow every rule in docs/policy.md."
        )
        .contains(&"out/passwords.txt".to_string()));

        // Non-blocking: "don't forget to write" is not a negated part.
        assert_eq!(
            writes("Write out/a.txt and don't forget to write out/b.txt"),
            v(&["out/a.txt", "out/b.txt"])
        );
        assert_eq!(
            writes("Do not forget to write out/a.txt"),
            v(&["out/a.txt"])
        );
        // Real negated parts are still cut.
        assert_eq!(
            writes("Write out/a.txt but do not delete notes.txt"),
            v(&["out/a.txt"])
        );
    }

    #[test]
    fn goal_coverage_review_6431292639_reference_files_are_not_write_targets() {
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // 1. "according to <file>" is a reference, not a destination.
        for g in [
            "Update config.json according to docs/spec.md",
            "Update config.json per docs/spec.md",
            "Update config.json based on docs/spec.md",
            "Update config.json using docs/spec.md",
            "Update config.json similar to old.txt",
        ] {
            let w = writes(g);
            assert_eq!(w, v(&["config.json"]), "{g:?}");
        }
        assert!(!writes("Update config.json according to docs/spec.md")
            .contains(&"docs/spec.md".to_string()));

        // 2. Trailing reference files are not write targets.
        let passwords = "Write out/passwords.txt with 3 different passwords, one per line, that each follow every rule in docs/policy.md.";
        assert_eq!(writes(passwords), v(&["out/passwords.txt"]));
        assert!(!writes(passwords).contains(&"docs/policy.md".to_string()));
        let based = "Write the output to out/a.txt based on input.txt";
        assert_eq!(writes(based), v(&["out/a.txt"]));
        assert!(!writes(based).contains(&"input.txt".to_string()));
        assert_eq!(
            writes("Write out/a.txt and out/b.txt based on input.txt"),
            v(&["out/a.txt", "out/b.txt"])
        );
        assert_eq!(
            writes("Write out/a.txt with the contents of notes.txt"),
            v(&["out/a.txt"])
        );

        // Earlier cases still hold.
        for (g, expect) in [
            (
                "Write out/a.txt and out/b.txt",
                vec!["out/a.txt", "out/b.txt"],
            ),
            (
                "Write out/a.txt and don't forget to write out/b.txt",
                vec!["out/a.txt", "out/b.txt"],
            ),
            ("Update config.json in place", vec!["config.json"]),
            ("Update key in config.json", vec!["config.json"]),
            ("Write notes.txt to out/a.txt", vec!["out/a.txt"]),
            (
                "Create a backup of config.json in out/backup.json",
                vec!["out/backup.json"],
            ),
            (
                "Put the contents of notes.txt in out/a.txt",
                vec!["out/a.txt"],
            ),
            (
                "Write the diff of old.txt and new.txt to out/diff.txt",
                vec!["out/diff.txt"],
            ),
            (
                "Write a summary of README.md to out/summary.md",
                vec!["out/summary.md"],
            ),
            ("Copy notes.txt to out/a.txt", vec!["out/a.txt"]),
            ("Rename old.txt to new.txt", vec!["new.txt"]),
            (
                "Generate a copy of config.json in out/config.json",
                vec!["out/config.json"],
            ),
            ("Write out/a.txt with hello", vec!["out/a.txt"]),
        ] {
            assert_eq!(writes(g), v(&expect), "{g:?}");
        }
        assert!(writes("Write a summary of README.md to the user").is_empty());
    }

    #[test]
    fn goal_coverage_review_6431440047_file_extensions_are_not_tables() {
        let targets = |g: &str| -> Vec<(TargetKind, String)> {
            let mut v: Vec<(TargetKind, String)> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.targets.iter().map(|t| (t.kind, t.value.clone())))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v.dedup();
            v
        };
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let f = |v: &str| (TargetKind::File, v.to_string());
        let tb = |v: &str| (TargetKind::Table, v.to_string());

        assert_eq!(
            writes("Update config.json with new values"),
            vec!["config.json".to_string()]
        );
        assert_eq!(
            targets("Update config.json with new values"),
            vec![f("config.json")]
        );
        assert_eq!(
            targets("Update config.json and out/b.txt with new values"),
            vec![f("config.json"), f("out/b.txt")]
        );
        assert_eq!(
            writes("Update config.json and out/b.txt with new values"),
            vec!["config.json".to_string(), "out/b.txt".to_string()]
        );
        assert_eq!(
            targets("Update config.yaml and out/b.txt with new values"),
            vec![f("config.yaml"), f("out/b.txt")]
        );
        for g in [
            "Update config.json with new values",
            "Update config.json and out/b.txt with new values",
            "Update config.yaml and out/b.txt with new values",
        ] {
            assert!(
                !targets(g)
                    .iter()
                    .any(|(k, v)| *k == TargetKind::Table || v == "json" || v == "yaml"),
                "{g:?}"
            );
        }

        // Real SQL table targets still work.
        for (g, table) in [
            ("Update the users table with new values", "users"),
            ("Insert into orders values (1, 2)", "orders"),
            ("Insert a row into the orders table", "orders"),
            ("Update public.orders set x = 1", "orders"),
            ("Update the json table with new values", "json"),
        ] {
            assert_eq!(targets(g), vec![tb(table)], "{g:?}");
            assert_eq!(writes(g), vec![table.to_string()], "{g:?}");
        }
    }

    #[test]
    fn goal_coverage_table_sharing_a_file_stem_is_kept() {
        let targets = |g: &str| -> Vec<(TargetKind, String)> {
            let mut v: Vec<(TargetKind, String)> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.targets.iter().map(|t| (t.kind, t.value.clone())))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v.dedup();
            v
        };
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let f = |v: &str| (TargetKind::File, v.to_string());
        let tb = |v: &str| (TargetKind::Table, v.to_string());

        // A separate file that shares the table's stem does not drop the table.
        let g = "Delete old rows from the logs table and write out/logs.txt";
        assert_eq!(targets(g), vec![tb("logs"), f("out/logs.txt")]);
        assert!(writes(g).contains(&"logs".to_string()), "{:?}", writes(g));
        assert!(
            writes(g).contains(&"out/logs.txt".to_string()),
            "{:?}",
            writes(g)
        );

        // A table named in its own right is kept even when a file has that extension.
        for g in [
            "Delete rows from the json table and write config.json",
            "Delete rows from json and write config.json",
            "Update the json table and write config.json",
        ] {
            assert!(targets(g).contains(&tb("json")), "{g:?}: {:?}", targets(g));
            assert!(
                targets(g).contains(&f("config.json")),
                "{g:?}: {:?}",
                targets(g)
            );
        }

        // The extension misread is still dropped.
        for g in [
            "Update config.json with new values",
            "Update config.json and out/b.txt with new values",
            "Update config.yaml and out/b.txt with new values",
        ] {
            assert!(
                !targets(g).iter().any(|(k, _)| *k == TargetKind::Table),
                "{g:?}: {:?}",
                targets(g)
            );
        }
    }

    #[test]
    fn goal_coverage_review_6433430708_extension_tables_named_as_files_or_sources() {
        let targets = |g: &str| -> Vec<(TargetKind, String)> {
            let mut v: Vec<(TargetKind, String)> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.targets.iter().map(|t| (t.kind, t.value.clone())))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v.dedup();
            v
        };
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };

        // "json file" describes the file: "json" is not a table.
        for g in [
            "Update the json file config.json with new values",
            "Update the json config config.json with new values",
            "Update the yaml file config.yaml with new values",
        ] {
            assert!(
                !targets(g).iter().any(|(k, _)| *k == TargetKind::Table),
                "{g:?}: {:?}",
                targets(g)
            );
            assert!(!writes(g).contains(&"json".to_string()), "{g:?}");
            assert!(!writes(g).contains(&"yaml".to_string()), "{g:?}");
        }
        assert_eq!(
            writes("Update the json file config.json with new values"),
            vec!["config.json".to_string()]
        );

        // A table named only as a source or reference is not a write target.
        for g in [
            "Update config.json with values from the json table",
            "Update config.json according to the json table",
            "Update config.json using the json table",
            "Update config.json based on the json table",
        ] {
            assert_eq!(writes(g), vec!["config.json".to_string()], "{g:?}");
            assert!(!writes(g).contains(&"json".to_string()), "{g:?}");
        }

        // Tables that are written are still required.
        assert!(
            writes("Delete old rows from the logs table and write out/logs.txt")
                .contains(&"logs".to_string())
        );
        assert!(
            writes("Delete rows from the json table and write config.json")
                .contains(&"json".to_string())
        );
        assert_eq!(
            writes("Update the json table with new values"),
            vec!["json".to_string()]
        );
    }

    #[test]
    fn goal_coverage_review_6433636058_utf8_clauses_sources_and_file_nouns() {
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let has_table_write = |g: &str, name: &str| {
            goal_target_requirements(g).iter().any(|c| {
                c.write_targets
                    .iter()
                    .any(|t| t.kind == TargetKind::Table && t.value == name)
            })
        };

        // 1. Multi-byte table names do not panic.
        for g in [
            "Update foo-über using the über table",
            "Update sub/über.txt using the über table",
        ] {
            let _ = goal_target_requirements(g);
        }
        assert!(!has_table_write(
            "Update sub/über.txt using the über table",
            "über"
        ));

        // 2. A table named in another clause, a negated part, or a read clause does not make
        // the extension misread of a file a table write.
        for g in [
            "Do not modify the json table. Update config.json with new values.",
            "Update config.json with new values, but do not touch the json table",
            "Read the json table and update config.json with new values",
            "Read the json table. Update config.json with new values",
            "Based on the json table, update config.json with new values",
        ] {
            assert!(!has_table_write(g, "json"), "{g:?}: {:?}", writes(g));
            assert!(writes(g).contains(&"config.json".to_string()), "{g:?}");
        }

        // 3. Format wording plus a source table in one clause.
        assert!(!has_table_write(
            "Update the json file config.json with values from the json table",
            "json"
        ));
        assert_eq!(
            writes("Update the json file config.json with values from the json table"),
            vec!["config.json".to_string()]
        );
        assert!(!has_table_write(
            "Update the yaml config config.yaml based on the yaml table",
            "yaml"
        ));

        // 4. "from the json file" is a file; a parenthesized column list is SQL.
        assert!(!has_table_write(
            "Delete old rows from the json file and write config.json",
            "json"
        ));
        assert!(has_table_write(
            "INSERT INTO json (data) VALUES ('{}') and write config.json",
            "json"
        ));

        // Earlier cases still hold.
        assert!(has_table_write(
            "Delete old rows from the logs table and write out/logs.txt",
            "logs"
        ));
        assert!(has_table_write(
            "Delete rows from the json table and write config.json",
            "json"
        ));
        assert_eq!(
            writes("Update the json table with new values"),
            vec!["json".to_string()]
        );
        assert_eq!(
            writes("Update config.json with values from the json table"),
            vec!["config.json".to_string()]
        );
    }

    #[test]
    fn goal_coverage_review_6433916300_schema_tables_and_excluded_mentions() {
        let writes = |g: &str| -> Vec<String> {
            let mut w: Vec<String> = goal_target_requirements(g)
                .iter()
                .flat_map(|c| c.write_targets.iter().map(|t| t.value.clone()))
                .collect();
            w.sort();
            w.dedup();
            w
        };
        let has_table_write = |g: &str, name: &str| {
            goal_target_requirements(g).iter().any(|c| {
                c.write_targets
                    .iter()
                    .any(|t| t.kind == TargetKind::Table && t.value == name)
            })
        };

        // 1. A schema-qualified table keeps its position, so a file after "from" is a source.
        assert_eq!(
            writes("Update public.users with values from input.csv"),
            vec!["users".to_string()]
        );
        assert!(has_table_write(
            "Update public.users with values from input.csv",
            "users"
        ));
        assert_eq!(
            writes("Insert into public.users values from input.csv"),
            vec!["users".to_string()]
        );
        assert_eq!(
            writes("Update schema.logs with values from logs.txt"),
            vec!["logs".to_string()]
        );
        assert_eq!(
            writes("Update app.users with values from data/users.csv"),
            vec!["users".to_string()]
        );
        // A file extension is still not a table position.
        assert_eq!(
            writes("Update config.json with new values"),
            vec!["config.json".to_string()]
        );
        let pos = target_positions(
            "update config.json with new values",
            &branch_targets("update config.json with new values"),
        );
        assert!(
            !pos.iter().any(|(_, t)| t.kind == TargetKind::Table),
            "{pos:?}"
        );
        let pos = target_positions(
            "update public.users with values from input.csv",
            &branch_targets("update public.users with values from input.csv"),
        );
        assert!(
            pos.iter()
                .any(|(p, t)| t.kind == TargetKind::Table && *p == "update public.".len()),
            "{pos:?}"
        );

        // 2. An excluded or left-alone table mention is not a required write.
        for g in [
            "Update config.json, not the json table",
            "Update config.json, but not the json table",
            "Update config.json instead of the json table",
            "Update config.json rather than the json table",
            "Update config.json except the json table",
            "Update config.json, leaving the json table unchanged",
            "Update config.json, keeping the json table unchanged",
        ] {
            assert!(!has_table_write(g, "json"), "{g:?}: {:?}", writes(g));
            assert_eq!(writes(g), vec!["config.json".to_string()], "{g:?}");
        }

        // "alone" after the table excludes it only as "leave/let ... alone".
        for g in [
            "Update config.json, leaving the json table alone",
            "Update config.json and leave the json table alone",
            "Update config.json; the json table is left alone",
        ] {
            assert!(!has_table_write(g, "json"), "{g:?}: {:?}", writes(g));
            assert_eq!(writes(g), vec!["config.json".to_string()], "{g:?}");
        }
        // "alone" meaning "only" keeps the table as a required write.
        for g in [
            "Update the json table alone, not config.json",
            "Update the json table alone and write config.json",
        ] {
            assert!(has_table_write(g, "json"), "{g:?}: {:?}", writes(g));
        }
        for g in [
            "leave the json table alone",
            "left the json table alone",
            "let the json table alone",
        ] {
            let ws = clause_words(g);
            let i = ws.iter().position(|w| w == "json").unwrap();
            assert!(table_mention_excluded(&ws, i), "{g:?}");
        }
        let ws = clause_words("update the json table alone");
        assert!(!table_mention_excluded(&ws, 2));

        // Tables that are written are still required.
        assert!(has_table_write(
            "Delete rows from the json table and write config.json",
            "json"
        ));
        assert!(has_table_write(
            "Update the json table and write config.json",
            "json"
        ));
        assert_eq!(
            writes("Update the json table with new values"),
            vec!["json".to_string()]
        );
        // Earlier review fixes still hold.
        for g in [
            "Do not modify the json table. Update config.json with new values.",
            "Update config.json with new values, but do not touch the json table",
            "Read the json table and update config.json with new values",
            "Update config.json with values from the json table",
        ] {
            assert!(!has_table_write(g, "json"), "{g:?}: {:?}", writes(g));
        }
    }
}
