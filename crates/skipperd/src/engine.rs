//! The loop and its state: conversations, runs, plans, traces, events.

use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde_json::{json, Value};
use skipper_contract::{redact_secrets, validate_front_matter, FrontMatterKind};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::config::{self, Resolved};
use crate::index::Index;
use crate::model::{self, ModelError};
use crate::paths::Paths;
use crate::plan::{self, PlanDoc};
use crate::trace::TraceFile;
use crate::util::{fnv_hex, new_id, now_ts};

pub const API_VERSION: u32 = 1;
pub const CAPABILITIES: &[&str] = &["chat", "sse", "plans", "traces", "index", "cancel"];
const MAX_MESSAGE: usize = 64 * 1024;
const HISTORY: usize = 40;

/// An HTTP status and a message, rendered as `{"error":"..."}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError(pub u16, pub String);

impl ApiError {
    fn new(status: u16, msg: impl Into<String>) -> Self {
        Self(status, msg.into())
    }
}

#[derive(Debug, Clone)]
pub struct BusEvent {
    pub conv: String,
    pub run: String,
    pub json: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunInfo {
    pub id: String,
    pub conv: String,
    pub state: String,
    pub alias: String,
    pub plan: String,
    pub trace: String,
    pub started: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip)]
    cancel: CancellationToken,
}

pub struct Engine {
    pub paths: Paths,
    index: Mutex<Index>,
    bus: broadcast::Sender<BusEvent>,
    runs: Mutex<HashMap<String, RunInfo>>,
    active: Mutex<HashMap<String, String>>,
    traces: Mutex<HashMap<String, Arc<Mutex<TraceFile>>>>,
    http: reqwest::Client,
    pub shutdown: CancellationToken,
}

fn valid_id(prefix: &str, id: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|b| (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn read_trace(paths: &Paths, conv: &str) -> Vec<Value> {
    fs::read_to_string(paths.trace(conv))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

impl Engine {
    /// Prepare the root, recover interrupted runs, and bring the index up to date.
    pub fn open(paths: Paths) -> Result<Arc<Self>, String> {
        for d in [paths.home.clone(), paths.plans(), paths.sessions(), paths.cache_dir.clone()] {
            fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let recovered = recover(&paths)?;
        if recovered > 0 {
            eprintln!("skipperd: closed {recovered} interrupted run(s) with run.end error");
        }
        let mut index = match Index::open(&paths.index()) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("skipperd: index unreadable ({e}); rebuilding from traces");
                for suffix in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{suffix}", paths.index().display()));
                }
                Index::open(&paths.index()).map_err(|e| format!("index: {e}"))?
            }
        };
        let n = index.sync(&paths.sessions(), &paths.home).map_err(|e| format!("index: {e}"))?;
        if n > 0 {
            eprintln!("skipperd: indexed {n} conversation(s)");
        }
        let (bus, _) = broadcast::channel(1024);
        Ok(Arc::new(Self {
            paths,
            index: Mutex::new(index),
            bus,
            runs: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            traces: Mutex::new(HashMap::new()),
            http: model::http_client(),
            shutdown: CancellationToken::new(),
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BusEvent> {
        self.bus.subscribe()
    }

    fn emit(&self, conv: &str, run: &str, json: Value) {
        let _ = self.bus.send(BusEvent { conv: conv.into(), run: run.into(), json });
    }

    fn trace(&self, conv: &str) -> Result<Arc<Mutex<TraceFile>>, String> {
        let mut map = lock(&self.traces);
        if let Some(t) = map.get(conv) {
            return Ok(t.clone());
        }
        let t = Arc::new(Mutex::new(
            TraceFile::open(&self.paths.trace(conv), conv).map_err(|e| e.to_string())?,
        ));
        map.insert(conv.to_string(), t.clone());
        Ok(t)
    }

    fn append(&self, conv: &str, run: &str, ty: &str, fields: Value) -> Result<Value, String> {
        let t = self.trace(conv)?;
        let r = lock(&t).append(run, ty, fields);
        if let Err(e) = &r {
            eprintln!("skipperd: trace {conv}: {e}");
        }
        r
    }

    pub fn health(&self) -> Value {
        let cfg = config::load(&self.paths.config());
        let exeat_sock = std::env::var_os("EXEAT_SOCKET")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".exeat/exeat.sock")));
        // Only checks that something listens there. Nothing under ~/.exeat is ever read.
        let exeat_reachable = exeat_sock.as_ref().is_some_and(|p| std::os::unix::net::UnixStream::connect(p).is_ok());
        json!({
            "ok": true,
            "name": "skipper",
            "version": env!("CARGO_PKG_VERSION"),
            "api_version": API_VERSION,
            "contract": skipper_contract::CONTRACT_VERSION,
            "capabilities": CAPABILITIES,
            "home": self.paths.home,
            "socket": self.paths.socket,
            "index": self.paths.index(),
            "config": match &cfg {
                Ok(c) => json!({
                    "ok": true,
                    "default_alias": c.models.default,
                    "mcp_servers": c.tools.mcp_servers.keys().collect::<Vec<_>>(),
                }),
                Err(e) => json!({"ok": false, "error": e}),
            },
            "exeat": {"reachable": exeat_reachable},
        })
    }

    /// `GET /v1/tools`: start each `trust: host` MCP server from config.yaml, list its tools,
    /// and stop it. Sandbox servers are listed but not started (they need exeat, M3).
    /// Almanac is found only here, by config; if it is absent the result just says so.
    pub async fn tools(&self) -> Result<Value, ApiError> {
        let cfg = config::load(&self.paths.config()).map_err(|e| ApiError::new(400, e))?;
        let mut servers = Vec::new();
        let mut memory: Option<String> = None;
        for (name, srv) in &cfg.tools.mcp_servers {
            let mut entry = json!({"name": name, "trust": srv.trust, "command": srv.command});
            if srv.trust != "host" {
                entry["status"] = json!("not started: sandbox servers run through exeat (M3)");
                servers.push(entry);
                continue;
            }
            match crate::mcp::list_tools(srv).await {
                Ok(tools) => {
                    let names: Vec<String> = tools
                        .iter()
                        .filter_map(|t| t["name"].as_str().map(|n| format!("{name}.{n}")))
                        .collect();
                    if memory.is_none() && names.iter().any(|n| n.ends_with(".memory.search")) {
                        memory = Some(name.clone());
                    }
                    entry["status"] = json!("ok");
                    entry["tools"] = json!(names);
                }
                Err(e) => {
                    entry["status"] = json!("error");
                    entry["error"] = json!(redact_secrets(&e));
                }
            }
            servers.push(entry);
        }
        Ok(json!({"servers": servers, "memory_server": memory}))
    }

    pub fn create_conversation(&self) -> Result<Value, ApiError> {
        let id = new_id("conv_");
        fs::create_dir_all(self.paths.conv_dir(&id)).map_err(|e| ApiError::new(500, e.to_string()))?;
        Ok(json!({"id": id, "created": now_ts()}))
    }

    pub fn list_conversations(&self) -> Result<Value, ApiError> {
        let mut ids: Vec<String> = fs::read_dir(self.paths.sessions())
            .map_err(|e| ApiError::new(500, e.to_string()))?
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| valid_id("conv_", n))
            .collect();
        ids.sort();
        ids.reverse(); // ULIDs sort by time: newest first
        let idx = lock(&self.index);
        let convs: Vec<Value> = ids
            .iter()
            .map(|id| {
                let row = idx.conv_stats(id).ok();
                let mut v = serde_json::to_value(row).unwrap_or(Value::Null);
                if v.is_null() {
                    v = json!({"id": id, "runs": 0});
                }
                if let Some(active) = lock(&self.active).get(id) {
                    v["active_run"] = json!(active);
                }
                v
            })
            .collect();
        Ok(json!({"conversations": convs}))
    }

    pub fn get_run(&self, id: &str) -> Result<Value, ApiError> {
        if let Some(r) = lock(&self.runs).get(id) {
            return Ok(serde_json::to_value(r).unwrap());
        }
        match lock(&self.index).get_run(id) {
            Ok(Some(r)) => Ok(serde_json::to_value(r).unwrap()),
            Ok(None) => Err(ApiError::new(404, format!("unknown run {id}"))),
            Err(e) => Err(ApiError::new(500, e.to_string())),
        }
    }

    pub fn cancel_run(&self, id: &str) -> Result<Value, ApiError> {
        let runs = lock(&self.runs);
        match runs.get(id) {
            Some(r) if r.state == "running" => {
                r.cancel.cancel();
                Ok(serde_json::to_value(r).unwrap())
            }
            Some(r) => Err(ApiError::new(409, format!("run {id} already ended ({})", r.state))),
            None => {
                drop(runs);
                self.get_run(id)?;
                Err(ApiError::new(409, format!("run {id} already ended")))
            }
        }
    }

    /// Start a run for one user message. Returns as soon as the run is recorded; progress
    /// arrives on `GET /v1/events`.
    pub fn post_message(self: &Arc<Self>, conv: &str, content: &str, alias: Option<&str>) -> Result<Value, ApiError> {
        if !valid_id("conv_", conv) || !self.paths.conv_dir(conv).is_dir() {
            return Err(ApiError::new(404, format!("unknown conversation {conv}")));
        }
        if content.trim().is_empty() {
            return Err(ApiError::new(400, "content is empty"));
        }
        if content.len() > MAX_MESSAGE {
            return Err(ApiError::new(413, format!("content is over {MAX_MESSAGE} bytes")));
        }
        if self.shutdown.is_cancelled() {
            return Err(ApiError::new(503, "skipperd is shutting down"));
        }
        let cfg = config::load(&self.paths.config()).map_err(|e| ApiError::new(400, e))?;
        let chain = cfg.resolve(alias).map_err(|e| ApiError::new(400, e))?;
        let run = new_id("run_");
        {
            let mut active = lock(&self.active);
            if let Some(other) = active.get(conv) {
                return Err(ApiError::new(409, format!("conversation {conv} already has a running run {other}")));
            }
            active.insert(conv.to_string(), run.clone());
        }
        let started = self.start_run(conv, &run, content, chain);
        if started.is_err() {
            lock(&self.active).remove(conv);
        }
        started
    }

    fn start_run(self: &Arc<Self>, conv: &str, run: &str, content: &str, chain: Vec<Resolved>) -> Result<Value, ApiError> {
        let content = redact_secrets(content);
        let alias = chain[0].alias.clone();
        let err500 = |e: String| ApiError::new(500, e);

        // The plan: reuse the conversation's plan if it is still there and valid, else a new one.
        let last_plan = read_trace(&self.paths, conv)
            .iter()
            .rev()
            .find(|e| e["type"] == "run.start")
            .and_then(|e| e["plan"].as_str().map(str::to_string));
        let step_id = std::sync::Mutex::new(String::new());
        let add = |p: &mut PlanDoc| {
            let id = p.next_step_id();
            p.add_step(&content, &id);
            p.set("status", "active");
            p.set("run", run);
            *lock(&step_id) = id;
        };
        let doc = match last_plan.as_deref().map(|rel| plan::update(&self.paths, rel, add)) {
            Some(Ok(doc)) => doc,
            other => {
                if let Some(Err(e)) = other {
                    eprintln!("skipperd: starting a new plan for {conv}: {e}");
                }
                let created = PlanDoc::create(&self.paths, conv, run, &content).map_err(err500)?;
                plan::update(&self.paths, &created.rel, add).map_err(err500)?
            }
        };
        let step = lock(&step_id).clone();
        let plan_hash = fnv_hex(doc.render().unwrap_or_default().as_bytes());

        self.append(conv, run, "run.start", json!({"alias": alias, "plan": doc.rel})).map_err(err500)?;
        self.append(conv, run, "message", json!({"role": "user", "content": content})).map_err(err500)?;
        self.append(conv, run, "file.change", json!({"path": doc.rel, "hash": plan_hash})).map_err(err500)?;

        let info = RunInfo {
            id: run.to_string(),
            conv: conv.to_string(),
            state: "running".into(),
            alias: alias.clone(),
            plan: doc.rel.clone(),
            trace: self.paths.rel(&self.paths.trace(conv)),
            started: now_ts(),
            ended: None,
            error: None,
            cancel: self.shutdown.child_token(),
        };
        let cancel = info.cancel.clone();
        lock(&self.runs).insert(run.to_string(), info.clone());
        self.emit(conv, run, json!({"type": "run", "run": info}));

        let me = self.clone();
        let (conv_s, run_s, plan_rel) = (conv.to_string(), run.to_string(), doc.rel.clone());
        tokio::spawn(async move {
            me.run_loop(conv_s, run_s, plan_rel, step, chain, cancel).await;
        });
        Ok(json!({"run": run, "conv": conv, "plan": doc.rel, "alias": alias, "trace": info.trace}))
    }

    async fn run_loop(
        self: Arc<Self>,
        conv: String,
        run: String,
        plan_rel: String,
        step: String,
        chain: Vec<Resolved>,
        cancel: CancellationToken,
    ) {
        let t0 = Instant::now();
        // Re-read the plan right before the model call: a person may have edited it.
        let plan_body = match PlanDoc::load(&self.paths, &plan_rel) {
            Ok(d) => d.body,
            Err(e) => format!("(the plan file could not be read: {e})"),
        };
        let mut messages = vec![json!({"role": "system", "content": system_prompt(&plan_rel, &plan_body)})];
        let history: Vec<Value> = read_trace(&self.paths, &conv)
            .into_iter()
            .filter(|e| e["type"] == "message" && (e["role"] == "user" || e["role"] == "assistant"))
            .map(|e| json!({"role": e["role"], "content": e["content"]}))
            .collect();
        let skip = history.len().saturating_sub(HISTORY);
        messages.extend(history.into_iter().skip(skip));

        let mut result: Result<(model::Outcome, Resolved), ModelError> = Err(ModelError::Connect("no alias".into()));
        for (i, target) in chain.iter().enumerate() {
            let _ = self.append(&conv, &run, "model.request", json!({"alias": target.alias, "model": target.model}));
            let (c, r) = (conv.clone(), run.clone());
            let bus = self.bus.clone();
            let out = model::stream_chat(&self.http, target, &messages, &cancel, |delta| {
                let _ = bus.send(BusEvent {
                    conv: c.clone(),
                    run: r.clone(),
                    json: json!({"type": "message", "conv": c, "run": r, "role": "assistant", "delta": delta}),
                });
            })
            .await;
            match out {
                Err(ModelError::Connect(e)) if i + 1 < chain.len() => {
                    let note = format!("cannot reach {} ({e}); trying {}", target.alias, chain[i + 1].alias);
                    let _ = self.append(&conv, &run, "message", json!({"role": "system", "content": redact_secrets(&note)}));
                    result = Err(ModelError::Connect(e));
                }
                other => {
                    result = other.map(|o| (o, target.clone()));
                    break;
                }
            }
        }

        let (status, error) = match result {
            Ok((out, target)) => {
                let content = redact_secrets(&out.content);
                let mut resp = json!({
                    "alias": target.alias, "model": target.model,
                    "input_tokens": out.input_tokens, "output_tokens": out.output_tokens, "ms": out.ms,
                });
                if out.estimated {
                    resp["tokens_estimated"] = json!(true);
                }
                if let Some(r) = &out.finish_reason {
                    resp["finish_reason"] = json!(r);
                }
                let _ = self.append(&conv, &run, "model.response", resp);
                let _ = self.append(&conv, &run, "message", json!({"role": "assistant", "content": content}));
                self.emit(&conv, &run, json!({"type": "message", "conv": conv, "run": run, "role": "assistant", "content": content}));
                self.finish_plan(&conv, &run, &plan_rel, &step, "done");
                let totals = json!({"input_tokens": out.input_tokens, "output_tokens": out.output_tokens, "tool_calls": 0, "ms": t0.elapsed().as_millis() as u64});
                let _ = self.append(&conv, &run, "run.end", json!({"status": "success", "totals": totals}));
                self.write_summary(&conv, &run, "success", &target.alias, &plan_rel, &out, &content);
                ("success", None)
            }
            Err(ModelError::Cancelled) => {
                let why = if self.shutdown.is_cancelled() { "skipperd is shutting down" } else { "cancelled by you" };
                let _ = self.append(&conv, &run, "message", json!({"role": "system", "content": format!("Run cancelled: {why}.")}));
                self.finish_plan(&conv, &run, &plan_rel, &step, "cancelled");
                let _ = self.append(&conv, &run, "run.end", json!({"status": "cancelled", "totals": {"ms": t0.elapsed().as_millis() as u64}}));
                ("cancelled", None)
            }
            Err(e) => {
                let msg = redact_secrets(&e.to_string());
                let _ = self.append(&conv, &run, "message", json!({"role": "system", "content": format!("Model error: {msg}")}));
                let _ = self.append(&conv, &run, "run.end", json!({"status": "error", "totals": {"ms": t0.elapsed().as_millis() as u64}}));
                ("error", Some(msg))
            }
        };

        let info = {
            let mut runs = lock(&self.runs);
            let r = runs.get_mut(&run).expect("run registered");
            r.state = status.into();
            r.ended = Some(now_ts());
            r.error = error;
            r.clone()
        };
        lock(&self.active).remove(&conv);
        {
            let mut idx = lock(&self.index);
            if let Err(e) = idx.reindex_conv(&conv, &self.paths.trace(&conv), &self.paths.home) {
                eprintln!("skipperd: index {conv}: {e}");
            }
        }
        self.emit(&conv, &run, json!({"type": "run", "run": info}));
    }

    fn finish_plan(&self, conv: &str, run: &str, rel: &str, step: &str, status: &str) {
        let r = plan::update(&self.paths, rel, |p| {
            if status == "done" {
                p.tick(step);
            }
            p.set("status", status);
        });
        match r {
            Ok(doc) => {
                let hash = fnv_hex(doc.render().unwrap_or_default().as_bytes());
                let _ = self.append(conv, run, "file.change", json!({"path": rel, "hash": hash}));
            }
            Err(e) => {
                let _ = self.append(conv, run, "message", json!({"role": "system", "content": redact_secrets(&format!("Could not update the plan: {e}"))}));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_summary(&self, conv: &str, run: &str, status: &str, alias: &str, plan: &str, out: &model::Outcome, reply: &str) {
        let started = read_trace(&self.paths, conv)
            .iter()
            .find(|e| e["run"] == run && e["type"] == "run.start")
            .and_then(|e| e["ts"].as_str().map(str::to_string))
            .unwrap_or_else(now_ts);
        let mut fm = serde_yaml_ng::Mapping::new();
        for (k, v) in [
            ("schema", serde_yaml_ng::Value::from(1)),
            ("conv", conv.into()),
            ("run", run.into()),
            ("status", status.into()),
            ("started", started.into()),
            ("ended", now_ts().into()),
            ("alias", alias.into()),
            ("plan", plan.into()),
            ("input_tokens", out.input_tokens.into()),
            ("output_tokens", out.output_tokens.into()),
            ("tool_calls", 0.into()),
        ] {
            fm.insert(k.into(), v);
        }
        let preview: String = reply.chars().take(600).collect();
        let text = format!(
            "---\n{}---\n# Last run\n\nPlan: [{plan}](../../{plan})\n\n{preview}\n",
            serde_yaml_ng::to_string(&fm).unwrap_or_default()
        );
        if validate_front_matter(FrontMatterKind::SessionSummary, &text).is_empty() {
            let _ = crate::util::atomic_write(&self.paths.summary(conv), text.as_bytes());
        }
    }

    /// Cancel every running run and wait (briefly) for their run.end lines.
    pub async fn shutdown_runs(&self) {
        self.shutdown.cancel();
        for _ in 0..100 {
            if lock(&self.active).is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

fn system_prompt(plan_rel: &str, plan_body: &str) -> String {
    format!(
        "You are Skipper, a personal agent running on the user's own Mac. You have no tools yet, so answer directly and keep it short. Today is {}.\n\nThis conversation's plan is the Markdown file {plan_rel}. The user may edit it at any time: treat ticked boxes and new or reworded steps as instructions.\n\n<plan>\n{}\n</plan>",
        chrono::Local::now().format("%A, %B %-d, %Y"),
        plan_body.trim()
    )
}

/// Close runs that have `run.start` but no `run.end` (skipperd died mid-run).
pub fn recover(paths: &Paths) -> Result<usize, String> {
    let mut closed = 0;
    let Ok(entries) = fs::read_dir(paths.sessions()) else { return Ok(0) };
    for e in entries.flatten() {
        let conv = e.file_name().to_string_lossy().into_owned();
        let path = paths.trace(&conv);
        if !valid_id("conv_", &conv) || !path.exists() {
            continue;
        }
        let mut tf = TraceFile::open(&path, &conv).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut open: Vec<String> = Vec::new();
        for ev in read_trace(paths, &conv) {
            let run = ev["run"].as_str().unwrap_or_default().to_string();
            match ev["type"].as_str() {
                Some("run.start") => open.push(run),
                Some("run.end") => open.retain(|r| *r != run),
                _ => {}
            }
        }
        for run in open {
            tf.append(&run, "message", json!({"role": "system", "content": "skipperd stopped before this run finished; marked as error on restart."}))?;
            tf.append(&run, "run.end", json!({"status": "error"}))?;
            closed += 1;
        }
    }
    Ok(closed)
}

