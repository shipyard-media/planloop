//! Append-only Wake trace writer for `sessions/<conv_id>/trace.jsonl`.
//! Every line is checked against the contract schema before it is written.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use planloop_contract::{parse_rfc3339_nanos, validate_trace_event};
use serde_json::{Map, Value};

use crate::util::now_ts;

pub struct TraceFile {
    path: PathBuf,
    conv: String,
    next_seq: u64,
    last_ts: Option<(i128, String)>,
}

impl TraceFile {
    /// Open (or prepare to create) a trace. A torn last line from a crash is moved aside first.
    pub fn open(path: &Path, conv: &str) -> io::Result<Self> {
        repair_tail(path)?;
        let mut next_seq = 1;
        let mut last_ts = None;
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    if let Some(seq) = v["seq"].as_u64() {
                        next_seq = next_seq.max(seq + 1);
                    }
                    if let Some(ts) = v["ts"].as_str() {
                        if let Some(n) = parse_rfc3339_nanos(ts) {
                            last_ts = Some((n, ts.to_string()));
                        }
                    }
                }
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            conv: conv.to_string(),
            next_seq,
            last_ts,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one event. `fields` are the type-specific fields. Returns the written event.
    pub fn append(&mut self, run: &str, ty: &str, fields: Value) -> Result<Value, String> {
        let mut ts = now_ts();
        if let (Some((last_n, last_s)), Some(n)) = (&self.last_ts, parse_rfc3339_nanos(&ts)) {
            if n < *last_n {
                ts = last_s.clone(); // never let the wall clock go backwards in a trace
            }
        }
        let mut ev = Map::new();
        ev.insert("v".into(), 1.into());
        ev.insert("ts".into(), ts.clone().into());
        ev.insert("conv".into(), self.conv.clone().into());
        ev.insert("run".into(), run.into());
        ev.insert("seq".into(), self.next_seq.into());
        ev.insert("type".into(), ty.into());
        if let Value::Object(extra) = fields {
            for (k, v) in extra {
                ev.entry(k).or_insert(v);
            }
        }
        let ev = Value::Object(ev);
        let problems = validate_trace_event(&ev);
        if !problems.is_empty() {
            return Err(format!(
                "refusing to write invalid {ty} event: {}",
                problems.join("; ")
            ));
        }
        let mut line = serde_json::to_string(&ev).map_err(|e| e.to_string())?;
        line.push('\n');
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open {}: {e}", self.path.display()))?;
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        if ty == "run.end" {
            let _ = f.sync_data();
        }
        self.next_seq += 1;
        if let Some(n) = parse_rfc3339_nanos(&ts) {
            self.last_ts = Some((n, ts));
        }
        Ok(ev)
    }
}

/// If the file does not end in a newline, move the torn fragment to
/// `trace.jsonl.partial-<unix>` and truncate to the last complete line.
pub fn repair_tail(path: &Path) -> io::Result<Option<PathBuf>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if bytes.is_empty() || bytes.ends_with(b"\n") {
        return Ok(None);
    }
    let keep = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let side = path.with_file_name(format!("trace.jsonl.partial-{secs}"));
    fs::write(&side, &bytes[keep..])?;
    let f = OpenOptions::new().write(true).open(path)?;
    f.set_len(keep as u64)?;
    f.sync_all()?;
    Ok(Some(side))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_valid_lines_and_refuses_invalid() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("conv_01ABCD/trace.jsonl");
        let mut t = TraceFile::open(&p, "conv_01ABCD").unwrap();
        t.append(
            "run_01ABCD",
            "run.start",
            json!({"alias":"local/coder","plan":"plans/x.md"}),
        )
        .unwrap();
        assert!(t
            .append(
                "run_01ABCD",
                "message",
                json!({"role":"robot","content":"x"})
            )
            .is_err());
        t.append("run_01ABCD", "run.end", json!({"status":"success"}))
            .unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(
            planloop_contract::validate_trace_replay(&text).is_empty(),
            "{text}"
        );
        // Reopen continues the sequence.
        let t2 = TraceFile::open(&p, "conv_01ABCD").unwrap();
        assert_eq!(t2.next_seq, 3);
    }

    #[test]
    fn torn_tail_is_moved_aside() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("trace.jsonl");
        fs::write(&p, "{\"a\":1}\n{\"b\":").unwrap();
        let side = repair_tail(&p).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"a\":1}\n");
        assert_eq!(fs::read_to_string(side).unwrap(), "{\"b\":");
    }
}
