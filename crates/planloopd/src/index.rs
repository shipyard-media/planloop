//! `index.sqlite`: a derived mirror of the traces. Safe to delete; rebuilt on start.
//!
//! Planloop's tables are prefixed `planloop_` so the file can be shared with Logbook's
//! `docs`/`chunks` tables (open question in SPEC.md). Planloop's schema version lives in
//! `planloop_meta`, not `PRAGMA user_version`, until that ownership is agreed.

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

const SCHEMA_VERSION: i64 = 1;

pub struct Index {
    conn: Connection,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RunRow {
    pub id: String,
    pub conv: String,
    pub state: String,
    pub alias: Option<String>,
    pub plan: Option<String>,
    pub trace: String,
    pub started: String,
    pub ended: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ConvRow {
    pub id: String,
    pub title: Option<String>,
    pub runs: i64,
    pub last_run: Option<String>,
    /// How the last run went: `success`, `error`, `cancelled`, or `running`.
    pub last_state: Option<String>,
    pub updated: Option<String>,
}

fn stat(p: &Path) -> Option<(i64, i64)> {
    let m = fs::metadata(p).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as i64;
    Some((m.len() as i64, mtime))
}

impl Index {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS planloop_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let v: Option<String> = conn
            .query_row(
                "SELECT value FROM planloop_meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if v.as_deref() != Some(&SCHEMA_VERSION.to_string()) {
            conn.execute_batch(
                "DROP TABLE IF EXISTS planloop_events; DROP TABLE IF EXISTS planloop_runs; DROP TABLE IF EXISTS planloop_traces;",
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS planloop_traces (conv TEXT PRIMARY KEY, bytes INTEGER NOT NULL, mtime_ns INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS planloop_events (conv TEXT NOT NULL, seq INTEGER NOT NULL, run TEXT NOT NULL, type TEXT NOT NULL, ts TEXT NOT NULL, json TEXT NOT NULL, PRIMARY KEY (conv, seq));
             CREATE INDEX IF NOT EXISTS planloop_events_run ON planloop_events(run);
             CREATE TABLE IF NOT EXISTS planloop_runs (id TEXT PRIMARY KEY, conv TEXT NOT NULL, state TEXT NOT NULL, alias TEXT, plan TEXT, trace TEXT NOT NULL, started TEXT NOT NULL, ended TEXT, input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, title TEXT);
             CREATE INDEX IF NOT EXISTS planloop_runs_conv ON planloop_runs(conv);",
        )?;
        conn.execute(
            "INSERT INTO planloop_meta(key,value) VALUES('schema_version',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![SCHEMA_VERSION.to_string()],
        )?;
        Ok(Self { conn })
    }

    /// Reindex every conversation whose trace changed (size or mtime) since last time.
    pub fn sync(&mut self, sessions: &Path, root: &Path) -> rusqlite::Result<usize> {
        let mut n = 0;
        let Ok(entries) = fs::read_dir(sessions) else {
            return Ok(0);
        };
        for e in entries.flatten() {
            let conv = e.file_name().to_string_lossy().into_owned();
            if !conv.starts_with("conv_") {
                continue;
            }
            let trace = e.path().join("trace.jsonl");
            let Some((bytes, mtime)) = stat(&trace) else {
                continue;
            };
            let known: Option<(i64, i64)> = self
                .conn
                .query_row(
                    "SELECT bytes, mtime_ns FROM planloop_traces WHERE conv=?1",
                    params![conv],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if known != Some((bytes, mtime)) {
                self.reindex_conv(&conv, &trace, root)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Replace everything known about one conversation with what its trace says.
    pub fn reindex_conv(&mut self, conv: &str, trace: &Path, root: &Path) -> rusqlite::Result<()> {
        let text = fs::read_to_string(trace).unwrap_or_default();
        let rel_trace = trace
            .strip_prefix(root)
            .unwrap_or(trace)
            .to_string_lossy()
            .into_owned();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM planloop_events WHERE conv=?1", params![conv])?;
        tx.execute("DELETE FROM planloop_runs WHERE conv=?1", params![conv])?;
        let mut title: Option<String> = None;
        for line in text.lines() {
            let Ok(ev) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let s = |k: &str| ev[k].as_str().unwrap_or_default().to_string();
            let (run, ty, ts) = (s("run"), s("type"), s("ts"));
            tx.execute(
                "INSERT OR REPLACE INTO planloop_events(conv,seq,run,type,ts,json) VALUES(?1,?2,?3,?4,?5,?6)",
                params![conv, ev["seq"].as_i64().unwrap_or(0), run, ty, ts, line],
            )?;
            match ty.as_str() {
                "run.start" => {
                    tx.execute(
                        "INSERT OR REPLACE INTO planloop_runs(id,conv,state,alias,plan,trace,started) VALUES(?1,?2,'running',?3,?4,?5,?6)",
                        params![run, conv, ev["alias"].as_str(), ev["plan"].as_str(), rel_trace, ts],
                    )?;
                }
                "model.response" => {
                    tx.execute(
                        "UPDATE planloop_runs SET input_tokens=input_tokens+?2, output_tokens=output_tokens+?3 WHERE id=?1",
                        params![run, ev["input_tokens"].as_i64().unwrap_or(0), ev["output_tokens"].as_i64().unwrap_or(0)],
                    )?;
                }
                "message" if title.is_none() && ev["role"] == "user" => {
                    title = ev["content"].as_str().map(|c| crate::util::one_line(c, 60));
                    // Only photos or files: the first one's name.
                    if title.as_deref().is_some_and(|t| t.trim().is_empty()) {
                        title = ev["attachments"][0]["name"]
                            .as_str()
                            .map(|n| crate::util::one_line(n, 60))
                            .or(title);
                    }
                }
                "run.end" => {
                    tx.execute(
                        "UPDATE planloop_runs SET state=?2, ended=?3 WHERE id=?1",
                        params![run, ev["status"].as_str().unwrap_or("error"), ts],
                    )?;
                }
                _ => {}
            }
        }
        tx.execute(
            "UPDATE planloop_runs SET title=?2 WHERE conv=?1",
            params![conv, title],
        )?;
        if let Some((bytes, mtime)) = stat(trace) {
            tx.execute(
                "INSERT OR REPLACE INTO planloop_traces(conv,bytes,mtime_ns) VALUES(?1,?2,?3)",
                params![conv, bytes, mtime],
            )?;
        }
        tx.commit()
    }

    pub fn get_run(&self, id: &str) -> rusqlite::Result<Option<RunRow>> {
        self.conn
            .query_row(
                "SELECT id,conv,state,alias,plan,trace,started,ended,input_tokens,output_tokens FROM planloop_runs WHERE id=?1",
                params![id],
                |r| {
                    Ok(RunRow {
                        id: r.get(0)?,
                        conv: r.get(1)?,
                        state: r.get(2)?,
                        alias: r.get(3)?,
                        plan: r.get(4)?,
                        trace: r.get(5)?,
                        started: r.get(6)?,
                        ended: r.get(7)?,
                        input_tokens: r.get(8)?,
                        output_tokens: r.get(9)?,
                    })
                },
            )
            .optional()
    }

    pub fn conv_stats(&self, conv: &str) -> rusqlite::Result<ConvRow> {
        self.conn.query_row(
            "SELECT COUNT(*), MAX(title), (SELECT id FROM planloop_runs WHERE conv=?1 ORDER BY started DESC, id DESC LIMIT 1), MAX(COALESCE(ended, started)), (SELECT state FROM planloop_runs WHERE conv=?1 ORDER BY started DESC, id DESC LIMIT 1) FROM planloop_runs WHERE conv=?1",
            params![conv],
            |r| Ok(ConvRow { id: conv.to_string(), runs: r.get(0)?, title: r.get(1)?, last_run: r.get(2)?, updated: r.get(3)?, last_state: r.get(4)? }),
        )
    }

    /// What the agent made in every conversation, newest first: the trace events that showed a
    /// page or a file, and the replies that sent one. A page shown again later is there once,
    /// as it was shown last. `before` is where the page before this one ended.
    pub fn made(
        &self,
        before: Option<(&str, &str, i64)>,
        limit: usize,
    ) -> rusqlite::Result<Vec<(String, i64, String, Value)>> {
        let (ts, conv, seq) = before.unwrap_or(("\u{10ffff}", "", 0));
        let mut q = self.conn.prepare(
            "SELECT e.conv, e.seq, e.ts, e.json FROM planloop_events e
             WHERE (e.type='preview' OR (e.type='message' AND e.json LIKE '%\"attachments\"%'
                    AND json_extract(e.json,'$.role')='assistant'
                    AND json_array_length(e.json,'$.attachments')>0))
               AND (e.ts,e.conv,e.seq) < (?1,?2,?3)
               AND NOT (e.type='preview' AND EXISTS (SELECT 1 FROM planloop_events n
                    WHERE n.conv=e.conv AND n.seq>e.seq AND n.type='preview'
                    AND json_extract(n.json,'$.path')=json_extract(e.json,'$.path')))
             ORDER BY e.ts DESC, e.conv DESC, e.seq DESC LIMIT ?4",
        )?;
        let rows = q.query_map(params![ts, conv, seq, limit as i64], |r| {
            let json: String = r.get(3)?;
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                serde_json::from_str(&json).unwrap_or(Value::Null),
            ))
        })?;
        rows.collect()
    }

    /// Forget a deleted conversation.
    pub fn delete_conv(&mut self, conv: &str) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM planloop_events WHERE conv=?1", params![conv])?;
        tx.execute("DELETE FROM planloop_runs WHERE conv=?1", params![conv])?;
        tx.execute("DELETE FROM planloop_traces WHERE conv=?1", params![conv])?;
        tx.commit()
    }

    pub fn event_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM planloop_events", [], |r| r.get(0))
    }
}
