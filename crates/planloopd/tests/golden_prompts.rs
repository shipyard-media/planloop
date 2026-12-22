//! Golden-prompt E2E regression suite for real user workflows.
//!
//! Covers four end-to-end flows against isolated `planloopd` instances (temp dirs,
//! ephemeral local TCP ports, and per-test Unix sockets — zero external network or
//! API keys required):
//! 1. Receipt photo + bill-splitter web app (`split/index.html`) via `workflow: "auto"`.
//! 2. Multi-turn follow-up after cancelling an in-flight coding run (preserving goal,
//!    scope, and attachment context).
//! 3. Local-timezone reminder scheduling via persistent scheduler (both subscription
//!    CLI directive path and standard OpenAI-compatible `schedule__add` tool path).
//! 4. Plain conversational chat staying out of the coding workflow when no code or
//!    file change is requested.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot};

/// Serializes tests that mutate process-wide `EXEAT_SOCKET`.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Valid 1x1 transparent PNG bytes representing an uploaded receipt photo.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

// ---------- scripted local OpenAI-compatible model ----------

#[derive(Clone, Debug)]
enum MockReply {
    Text { content: String, delay_ms: u64 },
    ToolCalls { calls: Vec<(String, Value)> },
}

impl MockReply {
    fn text(s: impl Into<String>) -> Self {
        Self::Text {
            content: s.into(),
            delay_ms: 0,
        }
    }

    fn slow_text(s: impl Into<String>, delay_ms: u64) -> Self {
        Self::Text {
            content: s.into(),
            delay_ms,
        }
    }

    fn tool(name: &str, args: Value) -> Self {
        Self::ToolCalls {
            calls: vec![(name.to_string(), args)],
        }
    }
}

#[derive(Clone, Default)]
struct ScriptedModel {
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ScriptedModel {
    fn push(&self, reply: MockReply) {
        self.queue.lock().unwrap().push_back(reply);
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn sse_data(v: Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {v}\n\n")))
}

async fn local_completions(State(st): State<ScriptedModel>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.requests.lock().unwrap().push(v);
    let reply = st
        .queue
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| MockReply::text("Done."));

    match reply {
        MockReply::Text { content, delay_ms } => {
            if delay_ms > 0 {
                let s = stream::unfold(0u32, move |i| {
                    let content = content.clone();
                    async move {
                        if i >= 40 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(delay_ms / 40 + 5)).await;
                        let delta = if i == 0 { content } else { ".".to_string() };
                        Some((
                            sse_data(json!({
                                "choices": [{"index": 0, "delta": {"content": delta}}]
                            })),
                            i + 1,
                        ))
                    }
                });
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(s))
                    .unwrap();
            }
            let chunks = vec![
                sse_data(json!({"choices": [{"index": 0, "delta": {"content": content}}]})),
                sse_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
                sse_data(
                    json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 40}}),
                ),
                Ok(Bytes::from("data: [DONE]\n\n")),
            ];
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream::iter(chunks)))
                .unwrap()
        }
        MockReply::ToolCalls { calls } => {
            let mut chunks = Vec::new();
            for (i, (name, args)) in calls.iter().enumerate() {
                chunks.push(sse_data(json!({
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": i,
                                "id": format!("call_{i}"),
                                "type": "function",
                                "function": {"name": name, "arguments": args.to_string()}
                            }]
                        }
                    }]
                })));
            }
            chunks.push(sse_data(
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            ));
            chunks.push(sse_data(
                json!({"choices": [], "usage": {"prompt_tokens": 150, "completion_tokens": 50}}),
            ));
            chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream::iter(chunks)))
                .unwrap()
        }
    }
}

struct LocalModelServer {
    base_url: String,
    script: ScriptedModel,
    _stop: oneshot::Sender<()>,
}

async fn start_local_model() -> LocalModelServer {
    let script = ScriptedModel::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(local_completions))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    LocalModelServer {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        script,
        _stop: tx,
    }
}

// ---------- mock exeat daemon on a temp Unix socket ----------

#[derive(Clone)]
struct MockSession {
    id: String,
    status: String,
    agent: String,
    exit_code: Option<i64>,
    log: String,
}

#[derive(Clone)]
struct MockExeat {
    agents: Vec<String>,
    events: broadcast::Sender<Value>,
    sessions: Arc<Mutex<Vec<MockSession>>>,
    run_requests: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<VecDeque<Vec<String>>>>,
}

async fn exeat_health() -> Response {
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "session": "ses_golden",
        "capabilities": ["approvals", "egress.v1"],
        "egress": {"providers": []}
    }))
    .into_response()
}

async fn exeat_setup(State(st): State<MockExeat>) -> Response {
    let agents: Vec<Value> = st
        .agents
        .iter()
        .map(|a| {
            json!({
                "name": a,
                "description": format!("{a} CLI"),
                "available": true,
                "auth": "subscription"
            })
        })
        .collect();
    axum::Json(json!({"ready": true, "agents": agents})).into_response()
}

async fn exeat_addons(State(st): State<MockExeat>) -> Response {
    let agents: Vec<Value> = st
        .agents
        .iter()
        .map(|a| json!({"name": a, "title": a, "installed": true, "signed_in": true}))
        .collect();
    axum::Json(json!({"agents": agents, "addons": []})).into_response()
}

async fn exeat_events(State(st): State<MockExeat>) -> Response {
    let rx = st.events.subscribe();
    let stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(v) => return Some((sse_data(v), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn exeat_start_run(
    State(st): State<MockExeat>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    st.run_requests.lock().unwrap().push(body.clone());
    let agent = body["agent"].as_str().unwrap_or("claude").to_string();
    let n = st.run_requests.lock().unwrap().len();
    let sbx = format!("sbx_golden{n:04}");
    st.sessions.lock().unwrap().push(MockSession {
        id: sbx.clone(),
        status: "running".into(),
        agent: agent.clone(),
        exit_code: None,
        log: String::new(),
    });
    let chunks = st
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| vec!["Done.".to_string()]);
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut full = String::new();
        for chunk in chunks {
            full.push_str(&chunk);
            let _ = st2
                .events
                .send(json!({"type": "output", "sandbox": sbx2, "delta": chunk}));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut list = st2.sessions.lock().unwrap();
        if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
            s.log = full;
            s.status = "exited".into();
            s.exit_code = Some(0);
        }
    });
    axum::Json(json!({"id": sbx, "status": "running", "agent": agent})).into_response()
}

async fn exeat_sessions(State(st): State<MockExeat>) -> Response {
    let list: Vec<Value> = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(
            |s| json!({"id": s.id, "status": s.status, "agent": s.agent, "exit_code": s.exit_code}),
        )
        .collect();
    axum::Json(json!({"sessions": list})).into_response()
}

async fn exeat_session_log(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let list = st.sessions.lock().unwrap();
    match list.iter().find(|s| s.id == id) {
        Some(s) => axum::Json(json!({"text": s.log, "truncated": false})).into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn exeat_stop_sandbox() -> Response {
    axum::Json(json!({"ok": true})).into_response()
}

struct MockExeatGuard {
    _stop: oneshot::Sender<()>,
    socket: PathBuf,
}

impl Drop for MockExeatGuard {
    fn drop(&mut self) {
        std::env::remove_var("EXEAT_SOCKET");
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn start_mock_exeat(
    dir: &Path,
    agents: Vec<&str>,
    replies: Vec<Vec<String>>,
) -> (MockExeatGuard, MockExeat) {
    let sock = dir.join("mock-exeat.sock");
    let _ = std::fs::remove_file(&sock);
    let (events, _) = broadcast::channel(64);
    let state = MockExeat {
        agents: agents.into_iter().map(str::to_string).collect(),
        events,
        sessions: Default::default(),
        run_requests: Default::default(),
        replies: Arc::new(Mutex::new(replies.into())),
    };
    let app = Router::new()
        .route("/v1/health", get(exeat_health))
        .route("/v1/setup", get(exeat_setup))
        .route("/v1/addons", get(exeat_addons))
        .route("/v1/events", get(exeat_events))
        .route("/v1/runs", post(exeat_start_run))
        .route("/v1/sessions", get(exeat_sessions).post(exeat_start_run))
        .route("/v1/sessions/{id}/log", get(exeat_session_log))
        .route("/v1/sandboxes/{id}/log", get(exeat_session_log))
        .route("/v1/sandboxes/{id}/stop", post(exeat_stop_sandbox))
        .with_state(state.clone());
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    std::env::set_var("EXEAT_SOCKET", &sock);
    (
        MockExeatGuard {
            _stop: tx,
            socket: sock,
        },
        state,
    )
}

// ---------- mock `exeat mcp` stdio server ----------

const MOCK_EXEAT_MCP_PY: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys

project = os.getcwd()
args = sys.argv[1:]
for i, a in enumerate(args):
    if a == "--project" and i + 1 < len(args):
        project = args[i + 1]

def respond(req_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        respond(req_id, {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-exeat-mcp", "version": "0"},
        })
    elif method == "tools/list":
        respond(req_id, {
            "tools": [
                {
                    "name": "read",
                    "description": "Read a file",
                    "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
                    "annotations": {"readOnlyHint": True}
                },
                {
                    "name": "write",
                    "description": "Write a file",
                    "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]},
                    "annotations": {"readOnlyHint": False}
                },
                {
                    "name": "exec",
                    "description": "Run a shell command",
                    "inputSchema": {"type": "object", "properties": {"command": {"type": "string"}, "timeout_secs": {"type": "integer"}}, "required": ["command"]},
                    "annotations": {"readOnlyHint": False}
                }
            ]
        })
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name")
        targs = params.get("arguments", {})
        if name == "write":
            rel = targs["path"].lstrip("/")
            full = os.path.join(project, rel)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as f:
                f.write(targs["content"])
            respond(req_id, {"content": [{"type": "text", "text": f"wrote {rel}"}], "isError": False})
        elif name == "read":
            rel = targs["path"].lstrip("/")
            full = os.path.join(project, rel)
            try:
                with open(full, "r", encoding="utf-8") as f:
                    data = f.read()
                respond(req_id, {"content": [{"type": "text", "text": data}], "isError": False})
            except Exception as e:
                respond(req_id, {"content": [{"type": "text", "text": f"error: {e}"}], "isError": True})
        elif name == "exec":
            cmd = targs["command"]
            p = subprocess.run(["sh", "-c", cmd], cwd=project, capture_output=True)
            sout = p.stdout.decode("utf-8", "surrogateescape")
            serr = p.stderr.decode("utf-8", "surrogateescape")
            text = "exit code %d\n" % p.returncode
            if sout:
                text += sout
                if not sout.endswith("\n"):
                    text += "\n"
            if serr.strip():
                text += "[stderr]\n" + serr
            respond(req_id, {
                "content": [{"type": "text", "text": text}],
                "isError": p.returncode != 0
            })
        else:
            respond(req_id, {"content": [{"type": "text", "text": f"unknown tool {name}"}], "isError": True})
"#;

fn write_mock_exeat_mcp(dir: &Path) -> PathBuf {
    let script = dir.join("mock-exeat-mcp.py");
    std::fs::write(&script, MOCK_EXEAT_MCP_PY).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 42 }\n").unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial"]);
}

// ---------- daemon harness ----------

struct Daemon {
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Self {
        let paths = Paths::under(root);
        let (tx, rx) = oneshot::channel::<()>();
        let sock = paths.socket.clone();
        let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
            let _ = rx.await;
        }));
        for _ in 0..800 {
            if UnixStream::connect(&sock).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Self {
            socket: sock,
            stop: Some(tx),
            handle,
        }
    }

    fn client(&self) -> Client {
        Client::new(self.socket.clone())
    }

    async fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(10), &mut self.handle)
            .await
            .expect("daemon shutdown hung")
            .unwrap()
            .unwrap();
    }
}

/// The project folder the test's config.yaml configures. New conversations get an empty folder
/// of their own (#104); a test about that project attaches its conversation to it.
fn cfg_project(root: &Path) -> String {
    let v: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&std::fs::read_to_string(root.join("config.yaml")).unwrap())
            .unwrap();
    v["exeat"]["tools"]["project"]
        .as_str()
        .or_else(|| v["exeat"]["projects"][0].as_str())
        .expect("a configured project")
        .to_string()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

fn validate_and_read_trace(root: &Path, conv: &str) -> Vec<Value> {
    let path = root.join("sessions").join(conv).join("trace.jsonl");
    let text = std::fs::read_to_string(&path).expect("trace.jsonl missing");
    let mut events = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        events.push(serde_json::from_str::<Value>(line).expect("valid trace json"));
    }
    let violations = validate_trace_replay(&text);
    assert!(
        violations.is_empty(),
        "trace replay violations: {violations:?}\ntrace:\n{text}"
    );
    events
}

async fn wait_for_run_end(socket: PathBuf, run_id: String) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let sock = socket.clone();
        let rid = run_id.clone();
        let run = blocking(move || {
            Client::new(sock)
                .call("GET", &format!("/v1/runs/{rid}"), None)
                .unwrap()
        })
        .await;
        let state = run["state"].as_str().unwrap_or("");
        if matches!(state, "success" | "failed" | "cancelled") {
            return run;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for run {run_id}: {run}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn upload_png_attachment(sock: PathBuf, conv: String, filename: &str) -> String {
    let name = filename.to_string();
    blocking(move || {
        let mut s = UnixStream::connect(&sock).unwrap();
        let req = format!(
            "POST /v1/conversations/{conv}/attachments?name={name} HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            TINY_PNG.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(TINY_PNG).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body: Value = serde_json::from_slice(&raw[split + 4..]).unwrap();
        body["id"].as_str().unwrap().to_string()
    })
    .await
}

const BILL_SPLITTER_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Receipt Bill Splitter</title>
</head>
<body>
  <main id="bill-splitter">
    <h1>Itemized Bill Splitter</h1>
    <ul id="items">
      <li data-item="Fish Tacos">
        <span class="item-name">Fish Tacos</span>
        <input class="split-qty" type="number" min="1" value="2" aria-label="Split quantity" />
        <label><input class="person-check" type="checkbox" checked /> Alex</label>
        <label><input class="person-check" type="checkbox" checked /> Sam</label>
        <input class="pct-slider" type="range" min="0" max="100" value="50" aria-label="Alex share %" />
        <span class="pct-label">50%</span>
      </li>
      <li data-item="Guacamole">
        <span class="item-name">Guacamole</span>
        <input class="split-qty" type="number" min="1" value="1" aria-label="Split quantity" />
        <label><input class="person-check" type="checkbox" checked /> Alex</label>
        <label><input class="person-check" type="checkbox" checked /> Sam</label>
        <input class="pct-slider" type="range" min="0" max="100" value="50" aria-label="Alex share %" />
        <span class="pct-label">50%</span>
      </li>
    </ul>
  </main>
</body>
</html>
"#;

// ============================================================================
// Workflow 1: Receipt photo + bill-splitter prompt (`split/index.html`)
// ============================================================================

#[tokio::test]
async fn golden_receipt_photo_bill_splitter_workflow() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&ws);
    std::fs::create_dir_all(ws.join("split")).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![], vec![]).await;
    let model = start_local_model().await;

    // Planner -> Coder write -> Coder summary -> Reviewer approve
    model.script.push(MockReply::text(
        "## Goal\nBuild an itemized bill-splitter web app from the attached receipt photo.\n\n\
         ## Deliverables\n- `split/index.html`\n\n\
         ## Required tests\n- `split/index.html`\n\n\
         ## Verify\n- `true`\n\n\
         ## Steps\n- [ ] Create `split/index.html` with itemized items, split quantities, person checkboxes, and per-item percentage sliders\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/index.html", "content": BILL_SPLITTER_HTML}),
    ));
    model.script.push(MockReply::text(
        "Built the itemized bill splitter in `split/index.html` with split quantities, checkboxes, and per-item percentage sliders.",
    ));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"split/index.html implements itemized items, split quantities, checkboxes, and per-item percentage sliders.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b", vision: true }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    # The coding workflow's golden path; on the default config this request takes the
    # single-turn artifact fast path (tests/artifact_fast_path.rs).
    single_turn_artifacts: false
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let att_id = upload_png_attachment(daemon.socket.clone(), conv.clone(), "receipt.png").await;

    // Rely on default workflow: "auto" (no explicit workflow: "code" override).
    let c1 = daemon.client();
    let conv1 = conv.clone();
    let att1 = att_id.clone();
    let posted = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({
                "content": "Build a bill-splitter web app in split/index.html for this receipt photo with itemized items, split quantities, checkboxes, and per-item percentage sliders.",
                "attachments": [att1]
            })),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(
        daemon.socket.clone(),
        posted["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(
        run["workflow"].is_object(),
        "receipt bill-splitter prompt should enter coding workflow under auto routing: {run}"
    );

    // Trace is valid and recorded workflow start + approved end.
    let trace = validate_and_read_trace(&root, &conv);
    assert!(trace.iter().any(|e| e["type"] == "workflow.start"));
    let wf_end = trace
        .iter()
        .find(|e| e["type"] == "workflow.end")
        .expect("workflow.end event");
    assert_eq!(wf_end["status"], "approved", "{wf_end}");

    // Both planner (first request) and reviewer (last request) received the receipt PNG inline.
    let reqs = model.script.requests();
    assert!(
        reqs.len() >= 4,
        "expected plan/code/review requests: {}",
        reqs.len()
    );
    assert!(
        reqs[0].to_string().contains("data:image/png;base64,"),
        "planner missing receipt image_url: {}",
        reqs[0]
    );
    assert!(
        reqs.last()
            .unwrap()
            .to_string()
            .contains("data:image/png;base64,"),
        "reviewer missing receipt image_url: {}",
        reqs.last().unwrap()
    );

    // Verify the written bill-splitter HTML artifact on disk.
    let html = std::fs::read_to_string(ws.join("split/index.html"))
        .expect("split/index.html should be written");
    assert!(html.contains("Fish Tacos") && html.contains("Guacamole"));
    assert!(
        html.contains(r#"type="number""#),
        "missing split quantity input"
    );
    assert!(
        html.contains(r#"type="checkbox""#),
        "missing person checkboxes"
    );
    assert!(
        html.contains(r#"type="range""#),
        "missing per-item % sliders"
    );
    assert!(html.contains("50%"), "missing percentage indicator");

    daemon.stop().await;
}

// ============================================================================
// Workflow 2: Multi-turn follow-up after a cancel
// ============================================================================

#[tokio::test]
async fn golden_followup_after_cancel_preserves_goal_and_context() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&ws);
    std::fs::create_dir_all(ws.join(".kip-tools")).unwrap();
    std::fs::create_dir_all(ws.join("split")).unwrap();
    std::fs::create_dir_all(ws.join("other-app")).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![], vec![]).await;
    let model = start_local_model().await;

    // Turn 1 planner streams slowly so we can reliably cancel it mid-flight.
    model.script.push(MockReply::slow_text(
        "## Goal\nDrafting bill splitter...",
        10_000,
    ));

    // Turn 2 (follow-up after cancel): planner -> coder write -> coder summary -> reviewer approve.
    model.script.push(MockReply::text(
        "## Goal\nBuild a simple single-file bill splitter with checkboxes and per-item percentage sliders.\n\n\
         ## Deliverables\n- `index.html`\n\n\
         ## Required tests\n- `index.html`\n\n\
         ## Verify\n- `true`\n\n\
         ## Steps\n- [ ] Write `split/index.html`\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/index.html", "content": BILL_SPLITTER_HTML}),
    ));
    model.script.push(MockReply::text(
        "Updated `split/index.html` with checkboxes and per-item percentage sliders.",
    ));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Follow-up after cancel completed cleanly in split/.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b", vision: true }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let att_id = upload_png_attachment(daemon.socket.clone(), conv.clone(), "receipt.png").await;

    // Turn 1: start the coding run with the original bill-splitter goal + receipt photo.
    let c1 = daemon.client();
    let conv1 = conv.clone();
    let att1 = att_id.clone();
    let posted1 = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({
                "content": "Build an itemized bill splitter in split for this receipt",
                "attachments": [att1]
            })),
        )
        .unwrap()
    })
    .await;
    let run1_id = posted1["run"].as_str().unwrap().to_string();

    // Wait until Turn 1 enters the plan stage, then cancel it mid-flight.
    let trace_path = root.join("sessions").join(&conv).join("trace.jsonl");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(&trace_path).unwrap_or_default();
        let started = text.lines().any(|l| {
            serde_json::from_str::<Value>(l).is_ok_and(|e| {
                e["type"] == "workflow.stage" && e["stage"] == "plan" && e["state"] == "started"
            })
        });
        if started {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "turn 1 plan stage never started:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The plan stage is marked started before the planner request reaches the model. On a
    // slow runner a cancel right after `started` can land before that request is sent, so
    // turn 1 never calls the model and every later request shifts down one slot. Wait until
    // the planner request is in flight (it streams for ~10 s) so the cancel is mid-flight.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while model.script.requests().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "turn 1 planner request never reached the model"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let c_cancel = daemon.client();
    let rid1 = run1_id.clone();
    blocking(move || {
        c_cancel
            .call("POST", &format!("/v1/runs/{rid1}/cancel"), None)
            .unwrap()
    })
    .await;

    let run1 = wait_for_run_end(daemon.socket.clone(), run1_id).await;
    assert_eq!(run1["state"], "cancelled", "{run1}");

    // Turn 2: follow-up refining the cancelled request WITHOUT repeating "split" or re-attaching the receipt.
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted2 = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({
                "content": "Keep the page simple and add checkboxes with per-item percentage sliders"
            })),
        )
        .unwrap()
    })
    .await;
    let run2 = wait_for_run_end(
        daemon.socket.clone(),
        posted2["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run2["state"], "success", "{run2}");

    // Trace is valid; both runs stayed scoped to "split" (no bogus new folder created).
    let trace = validate_and_read_trace(&root, &conv);
    let scopes: Vec<&str> = trace
        .iter()
        .filter(|e| e["type"] == "workflow.start")
        .filter_map(|e| e["scope"].as_str())
        .collect();
    assert_eq!(
        scopes,
        vec!["split", "split"],
        "follow-up after cancel must preserve prior scope"
    );

    let ends: Vec<&str> = trace
        .iter()
        .filter(|e| e["type"] == "workflow.end")
        .filter_map(|e| e["status"].as_str())
        .collect();
    assert_eq!(ends, vec!["cancelled", "approved"]);

    // Turn 2 planner and reviewer (last req) must preserve original goal and receipt image.
    let reqs = model.script.requests();
    assert!(
        reqs.len() >= 5,
        "expected turn 1 plan + turn 2 plan/code/review: {}",
        reqs.len()
    );
    // Pick the turn-2 planner request by content rather than by position.
    let turn2_plan = reqs
        .iter()
        .map(|r| r.to_string())
        .find(|t| t.contains("You are the planner") && t.contains("Keep the page simple"))
        .expect("turn 2 planner request not found");
    assert!(
        turn2_plan.contains("Build an itemized bill splitter in split for this receipt"),
        "turn 2 planner lost original goal after cancel: {turn2_plan}"
    );
    assert!(
        turn2_plan.contains("data:image/png;base64,"),
        "turn 2 planner lost turn 1 receipt photo after cancel: {turn2_plan}"
    );

    let turn2_review = reqs.last().unwrap().to_string();
    assert!(
        turn2_review.contains("## Original user request"),
        "turn 2 reviewer missing Original user request section: {turn2_review}"
    );
    assert!(
        turn2_review.contains("Build an itemized bill splitter in split for this receipt"),
        "turn 2 reviewer lost original goal after cancel: {turn2_review}"
    );
    assert!(
        turn2_review.contains("data:image/png;base64,"),
        "turn 2 reviewer lost receipt image after cancel: {turn2_review}"
    );

    assert!(ws.join("split/index.html").is_file());

    daemon.stop().await;
}

// ============================================================================
// Workflow 3: Local-timezone reminder scheduling (persistent scheduler)
// ============================================================================

#[tokio::test]
async fn golden_local_timezone_reminder_uses_persistent_scheduler() {
    let _guard = ENV_LOCK.lock().await;

    // --- Part A: Subscription agent (`agent/claude`) local-TZ reminder directive ---
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("home");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let replies = vec![vec![
            "I'll remind you every morning at 8:30 AM Pacific time to check build status.\n"
                .to_string(),
            "[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Check build status\",\"at\":\"08:30\",\"repeat\":{\"every\":\"day\"}}]]\n"
                .to_string(),
        ]];
        let (_exeat_guard, exeat) = start_mock_exeat(tmp.path(), vec!["claude"], replies).await;

        let yaml = format!(
            r#"schema: 1
models:
  default: agent/claude/claude-sonnet-5-5
  aliases:
    local/stub: {{ base_url: "http://127.0.0.1:1/v1", model: "stub" }}
conversations:
  auto_title: false
exeat:
  projects:
    - "{}"
  max_minutes: 1
"#,
            ws.display()
        );
        std::fs::write(root.join("config.yaml"), yaml).unwrap();

        let daemon = Daemon::start(&root).await;
        let c = daemon.client();
        let conv = blocking(move || c.create_conversation().unwrap()).await;

        let c1 = daemon.client();
        let conv1 = conv.clone();
        let posted = blocking(move || {
            c1.call(
                "POST",
                &format!("/v1/conversations/{conv1}/messages"),
                Some(&json!({
                    "content": "Remind me every morning at 8:30am to check build status",
                    "time_zone": "America/Los_Angeles"
                })),
            )
            .unwrap()
        })
        .await;
        let run = wait_for_run_end(
            daemon.socket.clone(),
            posted["run"].as_str().unwrap().into(),
        )
        .await;
        assert_eq!(run["state"], "success", "{run}");
        assert!(
            run["workflow"].is_null(),
            "reminder request should not enter coding workflow: {run}"
        );

        // Prompt sent to exeat must enforce America/Los_Angeles, forbid UTC/ephemeral timers,
        // and steer to the persistent planloop scheduler directive.
        {
            let reqs = exeat.run_requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            let prompt = reqs[0]["prompt"].as_str().unwrap();
            assert!(prompt.contains("America/Los_Angeles"), "{prompt}");
            assert!(prompt.contains("NEVER UTC"), "{prompt}");
            assert!(
                prompt.contains("CronCreate") && prompt.contains("sleep"),
                "missing anti-ephemeral-timer guidance: {prompt}"
            );
            assert!(prompt.contains("[[planloop:schedule.add"), "{prompt}");
        }

        // Persistent scheduler stores the recurring reminder in America/Los_Angeles (never UTC).
        let c2 = daemon.client();
        let conv2 = conv.clone();
        let sched = blocking(move || {
            c2.call("GET", &format!("/v1/schedule?conv={conv2}"), None)
                .unwrap()
        })
        .await;
        let items = sched["items"].as_array().expect("schedule items array");
        assert_eq!(items.len(), 1, "{sched}");
        assert_eq!(items[0]["kind"], "reminder");
        assert_eq!(items[0]["text"], "Check build status");
        assert_eq!(items[0]["time_zone"], "America/Los_Angeles");
        assert_eq!(items[0]["repeat"]["every"], "day");

        // Directive tag must be stripped from the stored assistant reply.
        let c3 = daemon.client();
        let conv3 = conv.clone();
        let msgs = blocking(move || {
            c3.call("GET", &format!("/v1/conversations/{conv3}/messages"), None)
                .unwrap()
        })
        .await;
        let assistant_text: String = msgs["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert!(!assistant_text.contains("[[planloop:"), "{assistant_text}");

        let trace = validate_and_read_trace(&root, &conv);
        assert!(
            !trace.iter().any(|e| e["type"] == "workflow.start"),
            "reminder must not start coding workflow"
        );

        daemon.stop().await;
    }

    // --- Part B: Standard OpenAI-compatible model (`schedule__add` tool) in local TZ ---
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("home");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        init_git_repo(&ws);

        let mcp = write_mock_exeat_mcp(tmp.path());
        let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![], vec![]).await;
        let model = start_local_model().await;

        model.script.push(MockReply::tool(
            "schedule__add",
            json!({
                "kind": "reminder",
                "text": "Review the release checklist",
                "at": "09:00"
            }),
        ));
        model.script.push(MockReply::text(
            "Done — I scheduled your reminder for 9:00 AM Pacific time.",
        ));

        let yaml = format!(
            r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: off
"#,
            model.base_url,
            ws.display(),
            mcp.display(),
        );
        std::fs::write(root.join("config.yaml"), yaml).unwrap();

        let daemon = Daemon::start(&root).await;
        let c = daemon.client();
        let conv = blocking(move || c.create_conversation().unwrap()).await;

        let c1 = daemon.client();
        let conv1 = conv.clone();
        let posted = blocking(move || {
            c1.call(
                "POST",
                &format!("/v1/conversations/{conv1}/messages"),
                Some(&json!({
                    "content": "Remind me at 9am tomorrow to review the release checklist",
                    "time_zone": "America/Los_Angeles"
                })),
            )
            .unwrap()
        })
        .await;
        let run = wait_for_run_end(
            daemon.socket.clone(),
            posted["run"].as_str().unwrap().into(),
        )
        .await;
        assert_eq!(run["state"], "success", "{run}");
        assert!(
            run["workflow"].is_null(),
            "reminder request must not enter coding workflow under auto routing: {run}"
        );

        // Verify the model was offered `schedule__add` and received local-TZ reminder notes.
        let reqs = model.script.requests();
        assert_eq!(reqs.len(), 2, "expected tool call + final reply");
        let first_req = reqs[0].to_string();
        assert!(
            first_req.contains("schedule__add"),
            "model missing schedule__add tool: {first_req}"
        );

        // Persistent scheduler persisted the item in America/Los_Angeles.
        let c2 = daemon.client();
        let conv2 = conv.clone();
        let sched = blocking(move || {
            c2.call("GET", &format!("/v1/schedule?conv={conv2}"), None)
                .unwrap()
        })
        .await;
        let items = sched["items"].as_array().expect("schedule items array");
        assert_eq!(items.len(), 1, "{sched}");
        assert_eq!(items[0]["kind"], "reminder");
        assert_eq!(items[0]["text"], "Review the release checklist");
        assert_eq!(items[0]["time_zone"], "America/Los_Angeles");

        let trace = validate_and_read_trace(&root, &conv);
        assert!(!trace.iter().any(|e| e["type"] == "workflow.start"));

        daemon.stop().await;
    }
}

// ============================================================================
// Workflow 4: Plain chat stays out of the coding workflow
// ============================================================================

#[tokio::test]
async fn golden_plain_chat_stays_out_of_coding_workflow() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&ws);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![], vec![]).await;
    let model = start_local_model().await;

    model.script.push(MockReply::text(
        "A Mutex allows only one reader or writer at a time, while a RwLock allows multiple concurrent readers or a single exclusive writer.",
    ));
    model.script.push(MockReply::text(
        "Salt mist drifts inland,\nSoftening the harbor bells,\nQuiet morning tide.",
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: off
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Turn 1: general technical question (no code/file change requested).
    let c1 = daemon.client();
    let conv1 = conv.clone();
    let posted1 = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({
                "content": "What is the difference between a mutex and a rwlock in Rust? Keep it brief."
            })),
        )
        .unwrap()
    })
    .await;
    let run1 = wait_for_run_end(
        daemon.socket.clone(),
        posted1["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run1["state"], "success", "{run1}");
    assert!(
        run1["workflow"].is_null(),
        "plain question should not enter coding workflow: {run1}"
    );

    // Turn 2: quick prose request (no code/file change requested).
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted2 = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({
                "content": "Write a short haiku about coastal fog."
            })),
        )
        .unwrap()
    })
    .await;
    let run2 = wait_for_run_end(
        daemon.socket.clone(),
        posted2["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run2["state"], "success", "{run2}");
    assert!(
        run2["workflow"].is_null(),
        "plain haiku request should not enter coding workflow: {run2}"
    );

    // Exactly 1 model request per turn (no tool-call demand or no_write_made nudges).
    let reqs = model.script.requests();
    assert_eq!(
        reqs.len(),
        2,
        "plain chat turns should each complete in 1 model turn without write nudges"
    );

    // Trace is valid and contains zero coding-workflow events.
    let trace = validate_and_read_trace(&root, &conv);
    assert!(!trace.iter().any(|e| {
        matches!(
            e["type"].as_str(),
            Some("workflow.start" | "workflow.stage" | "workflow.end")
        )
    }));

    // Workspace remains completely clean (no project scaffolding or stray files).
    let git_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&ws)
        .output()
        .unwrap();
    assert!(git_status.status.success());
    assert!(
        git_status.stdout.is_empty(),
        "plain chat must not touch workspace: {}",
        String::from_utf8_lossy(&git_status.stdout)
    );

    daemon.stop().await;
}

// ============================================================================
// Workflow 5: Negated coding phrases and everyday "unit" stay out of workflow
// ============================================================================

#[tokio::test]
async fn golden_negated_coding_stays_out_of_workflow_and_positive_enters() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&ws);
    std::fs::create_dir_all(ws.join("src")).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![], vec![]).await;
    let model = start_local_model().await;

    // Turn 1 (receipt repro chat) + Turn 2 (negated coding chat) + Turn 3 (everyday "unit")
    model.script.push(MockReply::text(
        "1. Fish Tacos — unit price $4.50\n2. Guacamole — unit price $3.00",
    ));
    model
        .script
        .push(MockReply::text("Two food items totaling $7.50 before tax."));
    model
        .script
        .push(MockReply::text("Updated: Guacamole unit price is $3.25."));

    // Turn 3 in a new conversation (genuine coding with negated constraint):
    // Planner -> Coder write -> Coder summary -> Reviewer approve
    model.script.push(MockReply::text(
        "## Goal\nFix the bug in src/parser.rs without breaking existing tests.\n\n\
         ## Deliverables\n- `src/parser.rs`\n\n\
         ## Required tests\n- `src/parser.rs`\n\n\
         ## Verify\n- `true`\n\n\
         ## Steps\n- [ ] Fix the bug in `src/parser.rs`\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/parser.rs", "content": "pub fn parse() -> bool { true }\n"}),
    ));
    model
        .script
        .push(MockReply::text("Fixed the bug in `src/parser.rs`."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fixed bug in src/parser.rs.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let chat_conv = blocking(move || c.create_conversation().unwrap()).await;

    // Turn 1: receipt repro prompt ("do not create a web page" + "unit price") must stay in chat.
    let c1 = daemon.client();
    let conv1 = chat_conv.clone();
    let posted1 = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({
                "content": "plain text in chat only; do not create a web page; list each item's unit price"
            })),
        )
        .unwrap()
    })
    .await;
    let run1 = wait_for_run_end(
        daemon.socket.clone(),
        posted1["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run1["state"], "success", "{run1}");
    assert!(
        run1["workflow"].is_null(),
        "receipt repro prompt should not enter coding workflow: {run1}"
    );

    // Turn 2: coordinated negated coding request must stay in chat.
    let c2 = daemon.client();
    let conv2 = chat_conv.clone();
    let posted2 = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({
                "content": "don't build an app or write code, just summarize these items"
            })),
        )
        .unwrap()
    })
    .await;
    let run2 = wait_for_run_end(
        daemon.socket.clone(),
        posted2["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run2["state"], "success", "{run2}");
    assert!(
        run2["workflow"].is_null(),
        "negated coding request should not enter coding workflow: {run2}"
    );

    // Chat trace is valid and contains zero coding-workflow events.
    let chat_trace = validate_and_read_trace(&root, &chat_conv);
    assert!(
        !chat_trace.iter().any(|e| {
            matches!(
                e["type"].as_str(),
                Some("workflow.start" | "workflow.stage" | "workflow.end")
            )
        }),
        "negated chat conversation must not start coding workflow"
    );

    // Workspace remains clean after the negated chat turns.
    let git_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&ws)
        .output()
        .unwrap();
    assert!(git_status.status.success());
    assert!(
        git_status.stdout.is_empty(),
        "negated chat must not touch workspace: {}",
        String::from_utf8_lossy(&git_status.stdout)
    );

    // Turn 3: everyday "unit price" with a positive verb ("update") stays in chat.
    let c5 = daemon.client();
    let conv5 = chat_conv.clone();
    let posted5 = blocking(move || {
        c5.call(
            "POST",
            &format!("/v1/conversations/{conv5}/messages"),
            Some(&json!({
                "content": "write a plain text breakdown and update the unit price of the guacamole"
            })),
        )
        .unwrap()
    })
    .await;
    let run5 = wait_for_run_end(
        daemon.socket.clone(),
        posted5["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run5["state"], "success", "{run5}");
    assert!(
        run5["workflow"].is_null(),
        "everyday 'unit price' request should not enter coding workflow: {run5}"
    );

    // Each chat turn completes in exactly one model request (no write nudges).
    assert_eq!(
        model.script.requests().len(),
        3,
        "negated/everyday chat turns should each complete in 1 model turn"
    );

    // Genuine coding prompt with negated constraint still enters coding workflow.
    let c3 = daemon.client();
    let code_conv = blocking(move || c3.create_conversation().unwrap()).await;
    let c4 = daemon.client();
    let code_conv_id = code_conv.clone();
    let posted3 = blocking(move || {
        c4.call(
            "POST",
            &format!("/v1/conversations/{code_conv_id}/messages"),
            Some(&json!({
                "content": "do not break existing tests, fix the bug in src/parser.rs"
            })),
        )
        .unwrap()
    })
    .await;
    let run3 = wait_for_run_end(
        daemon.socket.clone(),
        posted3["run"].as_str().unwrap().into(),
    )
    .await;
    assert_eq!(run3["state"], "success", "{run3}");
    assert!(
        run3["workflow"].is_object(),
        "genuine coding prompt with negation constraint should enter coding workflow: {run3}"
    );

    let code_trace = validate_and_read_trace(&root, &code_conv);
    assert!(code_trace.iter().any(|e| e["type"] == "workflow.start"));
    let wf_end = code_trace
        .iter()
        .find(|e| e["type"] == "workflow.end")
        .expect("workflow.end event");
    assert_eq!(wf_end["status"], "approved", "{wf_end}");

    // Genuine coding prompt with a descriptive negation still enters the coding workflow.
    let c6 = daemon.client();
    let desc_conv = blocking(move || c6.create_conversation().unwrap()).await;
    let c7 = daemon.client();
    let desc_conv_id = desc_conv.clone();
    let posted6 = blocking(move || {
        c7.call(
            "POST",
            &format!("/v1/conversations/{desc_conv_id}/messages"),
            Some(&json!({
                "content": "No output is returned from src/db.rs. Please fix it."
            })),
        )
        .unwrap()
    })
    .await;
    assert!(posted6["run"].is_string(), "{posted6}");
    // Routing decision only: wait for workflow.start in the trace, then stop the daemon.
    let trace_path = root.join("sessions").join(&desc_conv).join("trace.jsonl");
    let mut started = false;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&trace_path) {
            if text.contains("workflow.start") {
                started = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        started,
        "coding prompt with descriptive negation should start the coding workflow"
    );

    daemon.stop().await;
}
