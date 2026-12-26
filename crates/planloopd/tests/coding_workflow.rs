//! End-to-end integration tests for the built-in coding workflow (Phase 3 + Phase 4 OpenRouter
//! `usage.cost` + Bosun follow-ups). Every trace written is validated against both
//! `validate_trace_event` and `validate_trace_replay`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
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
use planloop_contract::{
    parse_front_matter, validate_front_matter, validate_trace_event, validate_trace_replay,
    FrontMatterKind,
};
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// Serialize tests that mutate `EXEAT_SOCKET`.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------- scripted mock model server (local + egress) ----------

#[derive(Clone)]
enum MockReply {
    Text {
        content: String,
        cost_usd: Option<f64>,
        delay_ms: u64,
    },
    ToolCalls {
        calls: Vec<(String, Value)>,
        cost_usd: Option<f64>,
    },
    Status(u16, String),
}

impl MockReply {
    fn text(s: impl Into<String>) -> Self {
        Self::Text {
            content: s.into(),
            cost_usd: None,
            delay_ms: 0,
        }
    }
    fn text_with_cost(s: impl Into<String>, cost_usd: f64) -> Self {
        Self::Text {
            content: s.into(),
            cost_usd: Some(cost_usd),
            delay_ms: 0,
        }
    }
    fn slow_text(s: impl Into<String>, delay_ms: u64) -> Self {
        Self::Text {
            content: s.into(),
            cost_usd: None,
            delay_ms,
        }
    }
    fn tool(name: &str, args: Value) -> Self {
        Self::ToolCalls {
            calls: vec![(name.to_string(), args)],
            cost_usd: None,
        }
    }
    fn tool_with_cost(name: &str, args: Value, cost_usd: f64) -> Self {
        Self::ToolCalls {
            calls: vec![(name.to_string(), args)],
            cost_usd: Some(cost_usd),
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

async fn handle_chat_completion(st: &ScriptedModel, body: Value) -> Response {
    st.requests.lock().unwrap().push(body);
    let reply = st
        .queue
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| MockReply::text("Done."));

    match reply {
        MockReply::Status(code, msg) => (
            StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            axum::Json(json!({"error": {"type": "rate_limit_error", "message": msg}})),
        )
            .into_response(),
        MockReply::Text {
            content,
            cost_usd,
            delay_ms,
        } => {
            if delay_ms > 0 {
                let s = stream::unfold(0u32, move |i| {
                    let content = content.clone();
                    async move {
                        if i >= 40 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(delay_ms / 40 + 5)).await;
                        if i == 0 {
                            Some((
                                sse_data(json!({
                                    "choices": [{"index": 0, "delta": {"content": content}}]
                                })),
                                i + 1,
                            ))
                        } else {
                            Some((
                                sse_data(json!({
                                    "choices": [{"index": 0, "delta": {"content": "."}}]
                                })),
                                i + 1,
                            ))
                        }
                    }
                });
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(s))
                    .unwrap();
            }
            let mut usage = json!({"prompt_tokens": 100, "completion_tokens": 40});
            if let Some(c) = cost_usd {
                usage["cost"] = json!(c);
            }
            let chunks = vec![
                sse_data(json!({"choices": [{"index": 0, "delta": {"content": content}}]})),
                sse_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
                sse_data(json!({"choices": [], "usage": usage})),
                Ok(Bytes::from("data: [DONE]\n\n")),
            ];
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream::iter(chunks)))
                .unwrap()
        }
        MockReply::ToolCalls { calls, cost_usd } => {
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
            let mut usage = json!({"prompt_tokens": 150, "completion_tokens": 50});
            if let Some(c) = cost_usd {
                usage["cost"] = json!(c);
            }
            chunks.push(sse_data(
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            ));
            chunks.push(sse_data(json!({"choices": [], "usage": usage})));
            chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream::iter(chunks)))
                .unwrap()
        }
    }
}

async fn local_completions(State(st): State<ScriptedModel>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    handle_chat_completion(&st, v).await
}

struct LocalModelServer {
    base_url: String,
    script: ScriptedModel,
}

async fn start_local_model() -> LocalModelServer {
    let script = ScriptedModel::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(local_completions))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    LocalModelServer {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        script,
    }
}

// ---------- mock exeat Unix socket daemon ----------

#[derive(Clone)]
struct MockSubSession {
    id: String,
    status: String,
    agent: String,
    exit_code: Option<i32>,
    log: String,
}

#[derive(Clone)]
struct MockExeat {
    providers: Vec<String>,
    agents: Vec<String>,
    models: ScriptedModel,
    egress_requests: Arc<Mutex<Vec<(String, String, Value)>>>,
    sub_run_requests: Arc<Mutex<Vec<Value>>>,
    sub_run_reply: Arc<Mutex<String>>,
    addons: Arc<Mutex<Value>>,
    sessions: Arc<Mutex<Vec<MockSubSession>>>,
    events: tokio::sync::broadcast::Sender<Value>,
}

async fn exeat_health(State(st): State<MockExeat>) -> Response {
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "capabilities": ["egress.v1", "approvals"],
        "egress": {"providers": st.providers}
    }))
    .into_response()
}

async fn exeat_setup(State(st): State<MockExeat>) -> Response {
    let mut agents: Vec<Value> = st
        .agents
        .iter()
        .map(|a| json!({"name": a, "available": true, "auth": "subscription"}))
        .collect();
    // A mock container `agy` (#101) is advertised as a signed-in subscription agent.
    if mock_container_agy_bin().is_some() && !st.agents.iter().any(|a| a == "agy") {
        agents.push(json!({"name": "agy", "available": true, "auth": "subscription", "subscription_signed_in": true}));
    }
    axum::Json(json!({"ready": true, "agents": agents})).into_response()
}

async fn exeat_addons(State(st): State<MockExeat>) -> Response {
    axum::Json(st.addons.lock().unwrap().clone()).into_response()
}

async fn exeat_events(State(st): State<MockExeat>) -> Response {
    let rx = st.events.subscribe();
    let s = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let line = format!(
                        "data: {}

",
                        ev
                    );
                    return Some((Ok::<Bytes, std::io::Error>(Bytes::from(line)), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(s))
        .unwrap()
}

// Mock of exeat running the unmodified `agy` CLI inside a container (#101): when
// `PLANLOOP_AGY_BIN` names an executable, the mock runs it in `body.project` with
// `body.command` plus `--model=<body.model>`, feeding `body.prompt` on stdin, and records
// the request so tests can assert the container contract.
fn mock_container_agy_bin() -> Option<PathBuf> {
    let raw = std::env::var_os("PLANLOOP_AGY_BIN")?;
    let p = PathBuf::from(raw);
    (p.is_absolute() && p.is_file()).then_some(p)
}

async fn run_mock_container_agy(bin: &Path, body: &Value) -> (String, i32) {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new(bin);
    if let Some(args) = body["command"].as_array() {
        for a in args.iter().filter_map(|a| a.as_str()) {
            cmd.arg(a);
        }
    }
    if let Some(m) = body["model"].as_str().filter(|m| !m.is_empty()) {
        cmd.arg(format!("--model={m}"));
    }
    if let Some(p) = body["project"].as_str() {
        cmd.current_dir(p);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (format!("mock container agy failed to start: {e}"), 127i32),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin
            .write_all(body["prompt"].as_str().unwrap_or("").as_bytes())
            .await;
    }
    match child.wait_with_output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.status.success() {
                text.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            (text, out.status.code().unwrap_or(1))
        }
        Err(e) => (format!("mock container agy failed: {e}"), 127i32),
    }
}

async fn exeat_start_run(
    State(st): State<MockExeat>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    st.sub_run_requests.lock().unwrap().push(body.clone());
    let agent = body["agent"].as_str().unwrap_or("claude").to_string();
    let n = st.sub_run_requests.lock().unwrap().len();
    let sbx = format!("sbx_wf{n:04}");
    let mut reply = st.sub_run_reply.lock().unwrap().clone();
    let mut exit = 0i32;
    if agent == "agy" {
        if let Some(bin) = mock_container_agy_bin() {
            let (text, code) = run_mock_container_agy(&bin, &body).await;
            reply = text;
            exit = code;
        }
    }
    st.sessions.lock().unwrap().push(MockSubSession {
        id: sbx.clone(),
        status: "running".into(),
        agent,
        exit_code: None,
        log: String::new(),
    });
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let _ = st2
            .events
            .send(json!({"type": "output", "sandbox": sbx2, "delta": reply.clone()}));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut list = st2.sessions.lock().unwrap();
        if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
            s.exit_code = Some(exit);
            s.log = reply.clone();
            s.status = "exited".into();
        }
    });
    axum::Json(json!({"id": sbx, "status": "running"})).into_response()
}

async fn exeat_sessions(State(st): State<MockExeat>) -> Response {
    let rows: Vec<Value> = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "status": s.status,
                "agent": s.agent,
                "exit_code": s.exit_code,
                "last_line": s.log,
            })
        })
        .collect();
    axum::Json(json!({"sessions": rows})).into_response()
}

async fn exeat_session_log(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let text = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.log.clone())
        .unwrap_or_default();
    (StatusCode::OK, text).into_response()
}

async fn exeat_egress_models(
    State(_st): State<MockExeat>,
    AxPath(provider): AxPath<String>,
) -> Response {
    let list = match provider.as_str() {
        "openai" => json!({"data": [{"id": "gpt-5"}, {"id": "gpt-5-mini"}]}),
        "anthropic" => json!({"data": [{"id": "claude-sonnet-4-5"}, {"id": "claude-haiku-4-5"}]}),
        "openrouter" => json!({"data": [{"id": "deepseek/deepseek-v4-pro-0813"}]}),
        _ => json!({"data": []}),
    };
    axum::Json(list).into_response()
}

async fn exeat_egress_chat(
    State(st): State<MockExeat>,
    AxPath((provider, rest)): AxPath<(String, String)>,
    body: Bytes,
) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.egress_requests
        .lock()
        .unwrap()
        .push((provider, rest, v.clone()));
    handle_chat_completion(&st.models, v).await
}

struct MockExeatGuard {
    _stop: oneshot::Sender<()>,
    socket: PathBuf,
    prev_agy: Option<std::ffi::OsString>,
    set_agy: bool,
}

impl Drop for MockExeatGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        if self.set_agy {
            match &self.prev_agy {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
}

async fn start_mock_exeat(dir: &Path, providers: Vec<&str>) -> (MockExeatGuard, MockExeat) {
    start_mock_exeat_with_agents(dir, providers, vec![]).await
}

async fn start_mock_exeat_with_agents(
    dir: &Path,
    providers: Vec<&str>,
    agents: Vec<&str>,
) -> (MockExeatGuard, MockExeat) {
    let sock = dir.join("mock-exeat.sock");
    let _ = std::fs::remove_file(&sock);
    let (events, _) = tokio::sync::broadcast::channel(64);
    let state = MockExeat {
        providers: providers.into_iter().map(str::to_string).collect(),
        agents: agents.into_iter().map(str::to_string).collect(),
        models: ScriptedModel::default(),
        egress_requests: Default::default(),
        sub_run_requests: Default::default(),
        sub_run_reply: Arc::new(Mutex::new(String::new())),
        addons: Arc::new(Mutex::new(json!({"agents": [], "addons": []}))),
        sessions: Default::default(),
        events,
    };
    let app = Router::new()
        .route("/v1/health", get(exeat_health))
        .route("/v1/setup", get(exeat_setup))
        .route("/v1/addons", get(exeat_addons))
        .route("/v1/events", get(exeat_events))
        .route("/v1/runs", post(exeat_start_run))
        .route("/v1/sessions", get(exeat_sessions).post(exeat_start_run))
        .route("/v1/sessions/{id}/log", get(exeat_session_log))
        .route("/v1/egress/{provider}/v1/models", get(exeat_egress_models))
        .route("/v1/egress/{provider}/{*rest}", post(exeat_egress_chat))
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
    let prev_agy = std::env::var_os("PLANLOOP_AGY_BIN");
    let set_agy = prev_agy.is_none();
    if set_agy {
        std::env::set_var("PLANLOOP_AGY_BIN", "none");
    }
    (
        MockExeatGuard {
            _stop: tx,
            socket: sock,
            prev_agy,
            set_agy,
        },
        state,
    )
}

// ---------- mock `exeat mcp` stdio server (python3) ----------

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
            # Mirror real exeat mcp (crates/exeat-cli/src/mcp.rs, exec) byte for byte:
            # text only, "exit code N\n<stdout>[stderr]\n<stderr>", a newline added after
            # stdout when it lacks one, and isError on any non-zero exit. No structuredContent.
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
            # Real exeat mcp clips every tool result to 60,000 characters.
            if len(text) > 60000:
                text = text[:60000] + "\n[cut at 60000 characters]"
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

fn init_git_repo(dir: &Path) -> String {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 0 }\n").unwrap();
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
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run(&["init", "-q"]);
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial"]);
    run(&["rev-parse", "HEAD"])
}

// ---------- daemon harness ----------

struct Daemon {
    root: PathBuf,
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
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Self {
            root: root.to_path_buf(),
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

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

fn validate_and_read_trace(root: &Path, conv: &str) -> Vec<Value> {
    let text =
        std::fs::read_to_string(root.join("sessions").join(conv).join("trace.jsonl")).unwrap();
    let replay_errs = validate_trace_replay(&text);
    assert!(
        replay_errs.is_empty(),
        "trace replay failed: {replay_errs:?}\n{text}"
    );
    let mut events = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap();
        let ev_errs = validate_trace_event(&v);
        assert!(ev_errs.is_empty(), "invalid trace event {v}: {ev_errs:?}");
        events.push(v);
    }
    events
}

/// The project folder a test's config.yaml configures (`exeat.tools.project`, else the first of
/// `exeat.projects`). New conversations get an empty folder of their own (#104); these tests
/// are about a configured project, so they attach their conversation to it, as a person
/// choosing that folder does.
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

fn write_cfg(root: &Path, yaml: &str) {
    let errs = planloop_contract::validate_config_yaml(yaml);
    assert!(errs.is_empty(), "invalid test config: {errs:?}\n{yaml}");
    std::fs::write(root.join("config.yaml"), yaml).unwrap();
}

async fn wait_for_run_end(client: Client, run_id: String) -> Value {
    blocking(move || {
        for _ in 0..400 {
            let v = client
                .call("GET", &format!("/v1/runs/{run_id}"), None)
                .unwrap();
            if !matches!(
                v["state"].as_str(),
                Some("running" | "queued" | "cancelling")
            ) {
                return v;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("run {run_id} did not finish in time");
    })
    .await
}

// ---------- Tests ----------

#[tokio::test]
async fn coding_workflow_happy_path_approves_and_validates_trace() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let base_sha = init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    // No coding agent on this Mac yet: the apps are told, and the work goes on without one.
    *exeat.addons.lock().unwrap() =
        json!({"agents": [{"name": "claude", "installed": false}], "addons": []});

    let planner = start_local_model().await;
    let coder = start_local_model().await;
    let reviewer = start_local_model().await;

    planner.script.push(MockReply::text(
        "## Goal\nReturn 42 from answer().\n\n## Deliverables\n- `src/lib.rs`\n\n## Required tests\n- `src/lib.rs`\n\n## Verify\n- `grep -q 42 src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs to return 42\n",
    ));
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    coder
        .script
        .push(MockReply::text("Updated src/lib.rs to return 42."));
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Cleanly returns 42.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/planner
  aliases:
    local/planner:  {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder:    {{ base_url: "{}", model: "deepseek-r1:7b" }}
    local/reviewer: {{ base_url: "{}", model: "llama3.3:8b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: require
    roles:
      planner: [local/planner]
      coder: [local/coder]
      reviewer: [local/reviewer]
      rereviewer: [local/reviewer]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        planner.base_url,
        coder.base_url,
        reviewer.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let c_sse = daemon.client();
    let offered = std::thread::spawn(move || {
        c_sse
            .events("")
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e["type"] == "coding_agents.offer")
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Update src/lib.rs to return 42"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(posted["workflow"], "coding");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let plan_rel = posted["plan"].as_str().unwrap().to_string();

    let run = wait_for_run_end(daemon.client(), run_id).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(run["workflow"]["kind"], "coding");

    let evs = validate_and_read_trace(&root, &conv);
    let wf_start = evs.iter().find(|e| e["type"] == "workflow.start").unwrap();
    assert_eq!(wf_start["base"], base_sha);
    assert_eq!(wf_start["cross_family"], true);
    let wf_verify = evs.iter().find(|e| e["type"] == "workflow.verify").unwrap();
    assert_eq!(wf_verify["ok"], true);
    let wf_review = evs.iter().find(|e| e["type"] == "workflow.review").unwrap();
    assert_eq!(wf_review["review"]["verdict"], "approve");
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "approved");
    assert_eq!(wf_end["revisions"], 0);
    assert_eq!(wf_end["verify_fixes"], 0);

    // Check plan front matter persisted workflow metadata and validates.
    let plan_text = std::fs::read_to_string(root.join(&plan_rel)).unwrap();
    assert!(validate_front_matter(FrontMatterKind::Plan, &plan_text).is_empty());
    let (fm, _) = parse_front_matter(&plan_text).unwrap();
    assert_eq!(fm["workflow"], "coding");
    assert_eq!(fm["base"], base_sha);
    assert_eq!(fm["status"], "done");

    let offer = blocking(move || offered.join().unwrap()).await.unwrap();
    assert_eq!(offer["conv"], conv.as_str());
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_review_loop_revises_and_rereviews_with_fresh_context() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let planner = start_local_model().await;
    let coder = start_local_model().await;
    let reviewer = start_local_model().await;
    let rereviewer = start_local_model().await;

    planner.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // First code pass writes 41 and outputs distinctive coder prose that MUST NOT reach reviewer.
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 41 }\n"}),
    ));
    coder
        .script
        .push(MockReply::text("SECRET_CODER_PROSE_MUST_NOT_LEAK"));

    // Reviewer requests changes.
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Returns 41 instead of 42.","blockers":[{"id":"b1","file":"src/lib.rs","line":1,"issue":"Should return 42","fix":"Change 41 to 42","kind":"bug","structural":false}]}"#,
    ));

    // Revise pass writes 42.
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    coder.script.push(MockReply::text("Fixed b1."));

    // Rereviewer approves.
    rereviewer.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Blocker b1 fixed.","checks":[{"id":"b1","fixed":true,"evidence":"Now returns 42."}],"blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/planner
  aliases:
    local/planner:    {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder:      {{ base_url: "{}", model: "deepseek-r1:7b" }}
    local/reviewer:   {{ base_url: "{}", model: "llama3.3:8b" }}
    local/rereviewer: {{ base_url: "{}", model: "gemma3:4b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    roles:
      planner: [local/planner]
      coder: [local/coder]
      reviewer: [local/reviewer]
      rereviewer: [local/rereviewer]
    verify:
      commands: ["test -f src/lib.rs"]
      planner_commands: never
"#,
        planner.base_url,
        coder.base_url,
        reviewer.base_url,
        rereviewer.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Implement answer() in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    let reviews: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.review")
        .collect();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[0]["stage"], "review");
    assert_eq!(reviews[0]["review"]["verdict"], "request_changes");
    assert_eq!(reviews[1]["stage"], "re_review");
    assert_eq!(reviews[1]["review"]["verdict"], "approve");

    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "approved");
    assert_eq!(wf_end["revisions"], 1);

    // Verify reviewer got fresh 2-message context with zero coder prose.
    let rev_reqs = reviewer.script.requests();
    assert_eq!(rev_reqs.len(), 1);
    assert_eq!(rev_reqs[0]["messages"].as_array().unwrap().len(), 2);
    assert!(!rev_reqs[0]
        .to_string()
        .contains("SECRET_CODER_PROSE_MUST_NOT_LEAK"));

    daemon.stop().await;
}

#[tokio::test]
async fn red_verify_revises_and_never_reaches_review_while_red() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let model = start_local_model().await;
    // 1. Planner
    model.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // 2. Coder writes broken value (verify fails!)
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 0 }\n"}),
    ));
    model.script.push(MockReply::text("Wrote initial draft."));
    // 3. Revise fixes it so verify passes!
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::text("Fixed verify failure."));
    // 4. Reviewer approves ONLY after green verify!
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good after verify passed.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["grep -q '42' src/lib.rs"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Make src/lib.rs return 42", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    let verifies: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.verify")
        .collect();
    assert_eq!(verifies.len(), 2);
    assert_eq!(verifies[0]["ok"], false);
    assert_eq!(verifies[1]["ok"], true);

    // Review must appear AFTER the second (green) verify, never after the red verify.
    let red_verify_seq = verifies[0]["seq"].as_u64().unwrap();
    let green_verify_seq = verifies[1]["seq"].as_u64().unwrap();
    let review = evs.iter().find(|e| e["type"] == "workflow.review").unwrap();
    let review_seq = review["seq"].as_u64().unwrap();
    assert!(review_seq > green_verify_seq && green_verify_seq > red_verify_seq);

    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "approved");
    assert_eq!(wf_end["verify_fixes"], 1);

    daemon.stop().await;
}

#[tokio::test]
async fn missing_required_test_makes_verify_red_even_when_commands_exit_zero() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Required tests\n- `tests/answer_test.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Coder only edits src/lib.rs, forgetting tests/answer_test.rs.
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::text("Updated src/lib.rs."));
    // Revise adds the missing required test file!
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "tests/answer_test.rs", "content": "#[test] fn ok() {}\n"}),
    ));
    model
        .script
        .push(MockReply::text("Added tests/answer_test.rs."));
    // Reviewer approves.
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Test added.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Add answer() and test", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    let verifies: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.verify")
        .collect();
    assert_eq!(verifies.len(), 2);
    assert_eq!(verifies[0]["results"][0]["exit_code"], 0);
    assert_eq!(verifies[0]["ok"], false);
    assert_eq!(
        verifies[0]["missing_tests"],
        json!(["tests/answer_test.rs"])
    );
    assert_eq!(verifies[1]["ok"], true);
    assert_eq!(verifies[1]["missing_tests"], json!([]));

    daemon.stop().await;
}

/// #148: a page change whose checks pass is done, even when the plan wrote sentences (and a
/// "None.") under Required tests. No file will ever have those names.
#[tokio::test]
async fn sentences_under_required_tests_never_block_a_change_whose_checks_pass() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Goal\nChange the letters to green.\n\n## Deliverables\n- `index.html` — make the text green\n\n## Required tests\n- The h1 rule contains `color: green`.\n- The old blue #1e63e9 no longer appears.\n- None.\n\n## Verify\n- `grep -q green index.html`\n\n## Steps\n- [ ] Edit index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": "<h1 style=\"color: green\">Hi</h1>\n"}),
    ));
    model
        .script
        .push(MockReply::text("The letters are green now."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Green.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Change the letters to green", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let evs = validate_and_read_trace(&root, &conv);
    let verifies: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.verify")
        .collect();
    assert_eq!(verifies.len(), 1, "{verifies:?}");
    assert_eq!(verifies[0]["ok"], true);
    assert_eq!(verifies[0]["missing_tests"], json!([]));
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "approved");

    daemon.stop().await;
}

/// kip#215: a coding job in Kip starts with one line in the chat on what it's about to do. The
/// planner writes it, it stays above the result, and the plan and the job never see it.
#[tokio::test]
async fn a_coding_job_in_kip_starts_with_one_line_in_the_chat() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "For the user: I'll make the letters green and check the page.\n\n## Goal\nGreen letters.\n\n## Deliverables\n- `index.html`\n\n## Steps\n- [ ] Edit index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": "<h1 style=\"color: green\">Hi</h1>\n"}),
    ));
    model
        .script
        .push(MockReply::text("The letters are green now."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Green.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Change the letters to green", "workflow": "code", "client": "kip"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let evs = validate_and_read_trace(&root, &conv);
    let c3 = daemon.client();
    let conv3 = conv.clone();
    let messages = blocking(move || {
        c3.call("GET", &format!("/v1/conversations/{conv3}/messages"), None)
            .unwrap()
    })
    .await;
    let said: Vec<&str> = messages["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant" && m["kind"].is_null())
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(said.len(), 2, "{messages}");
    assert_eq!(said[0], "I'll make the letters green and check the page.");
    // Before the work, and only there: not in the plan, and not in a step.
    let line = evs
        .iter()
        .position(|e| e["content"] == said[0])
        .expect("the line is in the trace");
    let code = evs
        .iter()
        .position(|e| e["type"] == "workflow.stage" && e["stage"] == "code")
        .unwrap();
    assert!(line < code);
    let rest: Vec<&Value> = evs.iter().filter(|e| e["content"] != said[0]).collect();
    assert!(
        !json!(rest).to_string().contains("For the user"),
        "{rest:?}"
    );
    let plan = std::fs::read_to_string(root.join(run["plan"].as_str().unwrap())).unwrap();
    assert!(plan.contains("Green letters."), "{plan}");
    assert!(!plan.contains("For the user"), "{plan}");
    // Only the planner is told to write it.
    let asked: Vec<bool> = model
        .script
        .requests()
        .iter()
        .map(|r| r.to_string().contains("For the user:"))
        .collect();
    assert!(asked[0] && !asked[1..].contains(&true), "{asked:?}");

    daemon.stop().await;
}

/// kip#154 and planloop#150: the question a stuck coding job asks is in everyday words, its
/// choices come as `options` to press, and the answer is matched by the choice.
#[tokio::test]
async fn a_stuck_coding_job_asks_in_plain_words_with_choices_to_press() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let planner = start_local_model().await;
    let coder = start_local_model().await;
    let reviewer = start_local_model().await;

    planner.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Initial code pass writes src/lib.rs. Subsequent revise passes return default "Done."
    // without touching any files (unchanged sha256 on both Revise #1 and Revise #2).
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 1 }\n"}),
    ));
    coder.script.push(MockReply::text("Wrote 1."));

    // Review #1 requests changes (blocker b1).
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Needs 42.","blockers":[{"id":"b1","issue":"Wrong value","kind":"bug"}]}"#,
    ));
    // Re-review #1 requests changes with a NEW blocker id b2 (not structural, still requests changes).
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Still wrong.","blockers":[{"id":"b2","issue":"Still wrong","kind":"bug"}]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/planner
  aliases:
    local/planner:  {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder:    {{ base_url: "{}", model: "deepseek-r1:7b" }}
    local/reviewer: {{ base_url: "{}", model: "llama3.3:8b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    max_revisions: 5
    escalate: ask
    roles:
      planner: [local/planner]
      coder: [local/coder]
      reviewer: [local/reviewer]
      rereviewer: [local/reviewer]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        planner.base_url,
        coder.base_url,
        reviewer.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let c3 = daemon.client();
    let asked = blocking(move || {
        for _ in 0..800 {
            let v = c3.call("GET", "/v1/approvals", None).unwrap();
            let list = v["approvals"]
                .as_array()
                .cloned()
                .or_else(|| v.as_array().cloned())
                .unwrap_or_default();
            if let Some(q) = list.into_iter().find(|a| a["kind"] == "question") {
                return q;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the stuck job never asked");
    })
    .await;
    let question = asked["question"].as_str().unwrap();
    assert!(
        question.starts_with(
            "The review still asks for changes I haven't managed to make. Should I keep trying, stop here"
        ),
        "{question}"
    );
    assert!(!question.contains("Coding workflow"), "{question}");
    let options = asked["options"].as_array().unwrap();
    assert_eq!(options[..2], [json!("Keep trying"), json!("Stop here")]);
    let id = asked["id"].as_str().unwrap().to_string();
    let c4 = daemon.client();
    blocking(move || {
        c4.call(
            "POST",
            &format!("/v1/approvals/{id}/answer"),
            Some(&json!({"text": "Stop here"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), run_id).await;
    assert_eq!(run["state"], "success", "{run}");
    let evs = validate_and_read_trace(&root, &conv);
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "stopped");
    daemon.stop().await;
}

#[tokio::test]
async fn no_progress_sha256_guard_escalates_on_second_unchanged_revise() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let planner = start_local_model().await;
    let coder = start_local_model().await;
    let reviewer = start_local_model().await;

    planner.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Initial code pass writes src/lib.rs. Subsequent revise passes return default "Done."
    // without touching any files (unchanged sha256 on both Revise #1 and Revise #2).
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 1 }\n"}),
    ));
    coder.script.push(MockReply::text("Wrote 1."));

    // Review #1 requests changes (blocker b1).
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Needs 42.","blockers":[{"id":"b1","issue":"Wrong value","kind":"bug"}]}"#,
    ));
    // Re-review #1 requests changes with a NEW blocker id b2 (not structural, still requests changes).
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Still wrong.","blockers":[{"id":"b2","issue":"Still wrong","kind":"bug"}]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/planner
  aliases:
    local/planner:  {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder:    {{ base_url: "{}", model: "deepseek-r1:7b" }}
    local/reviewer: {{ base_url: "{}", model: "llama3.3:8b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    max_revisions: 5
    escalate: stop
    roles:
      planner: [local/planner]
      coder: [local/coder]
      reviewer: [local/reviewer]
      rereviewer: [local/reviewer]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        planner.base_url,
        coder.base_url,
        reviewer.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "escalated");
    // Escalated right after 2nd unchanged revise pass without running a 3rd review.
    let revises: Vec<&Value> = evs
        .iter()
        .filter(|e| {
            e["type"] == "workflow.stage" && e["stage"] == "revise" && e["state"] == "finished"
        })
        .collect();
    assert_eq!(revises.len(), 2);
    let reviews: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.review")
        .collect();
    assert_eq!(reviews.len(), 2);

    daemon.stop().await;
}

#[tokio::test]
async fn cancellation_mid_workflow_closes_open_stage_and_emits_workflow_end() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let model = start_local_model().await;
    // Planner streams slowly so we can cancel mid-stage!
    model
        .script
        .push(MockReply::slow_text("## Deliverables\n- src/lib.rs", 2500));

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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Refactor src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();

    // Wait until workflow.stage plan started is in the trace (a fixed sleep races a slow
    // daemon start), then cancel while the slow planner is still streaming!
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
            "plan stage never started:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let c3 = daemon.client();
    let rid = run_id.clone();
    blocking(move || {
        c3.call("POST", &format!("/v1/runs/{rid}/cancel"), None)
            .unwrap()
    })
    .await;

    let run = wait_for_run_end(daemon.client(), run_id).await;
    assert_eq!(run["state"], "cancelled");

    // Trace MUST pass replay check (no unclosed stage, no unclosed workflow!).
    let evs = validate_and_read_trace(&root, &conv);
    let stages: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.stage")
        .collect();
    assert!(
        stages
            .iter()
            .any(|s| s["stage"] == "plan" && s["state"] == "started"),
        "{stages:?}"
    );
    assert!(
        stages
            .iter()
            .any(|s| s["stage"] == "plan" && s["state"] == "finished" && s["ok"] == false),
        "{stages:?}"
    );
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "cancelled");

    daemon.stop().await;
}

#[tokio::test]
async fn openrouter_usage_cost_surfaces_in_stage_usage_and_total() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) = start_mock_exeat(tmp.path(), vec!["openrouter", "openai"]).await;

    // 1. Planner (openai)
    exeat.models.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // 2. Coder (openrouter) returns usage.cost = 0.00425!
    exeat.models.push(MockReply::tool_with_cost(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
        0.003,
    ));
    exeat
        .models
        .push(MockReply::text_with_cost("Done.", 0.00125));
    // 3. Reviewer (openai)
    exeat.models.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Great.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: frontier/gpt
  aliases:
    frontier/gpt: {{ via: exeat, provider: openai, model: "gpt-5" }}
    or/deepseek:  {{ via: exeat, provider: openrouter, model: "deepseek/deepseek-v4-pro-0813" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    roles:
      planner: [frontier/gpt]
      coder: [or/deepseek]
      reviewer: [frontier/gpt]
      rereviewer: [frontier/gpt]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    let code_finished = evs
        .iter()
        .find(|e| e["type"] == "workflow.stage" && e["stage"] == "code" && e["state"] == "finished")
        .unwrap();
    let cost = code_finished["stage_usage"]["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.00425).abs() < 1e-6, "got cost={cost}");
    assert_eq!(code_finished["stage_usage"]["billing"], "api");
    assert_eq!(code_finished["stage_usage"]["estimated"], false);

    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    let total_cost = wf_end["stage_usage_total"]["cost_usd"].as_f64().unwrap();
    assert!(total_cost >= 0.00425 - 1e-6, "total_cost={total_cost}");

    daemon.stop().await;
}

#[tokio::test]
async fn workflow_settings_routes_override_reset_and_emit_sse() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec!["anthropic", "openai"]).await;

    let local = start_local_model().await;
    let yaml = format!(
        r#"schema: 1
models:
  default: local/coder
  aliases:
    local/coder:     {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    frontier/claude: {{ via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }}
    frontier/gpt:    {{ via: exeat, provider: openai, model: "gpt-5" }}
conversations:
  auto_title: false
"#,
        local.base_url
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;

    // Subscribe to SSE before PUT so we capture the workflows.coding event.
    let c_sse = daemon.client();
    let sse_handle = std::thread::spawn(move || {
        let events = c_sse.events("").unwrap();
        for ev in events {
            let ev = ev.unwrap();
            if ev["type"] == "workflows.coding" {
                return ev;
            }
        }
        panic!("SSE ended before workflows.coding event");
    });

    // Wait briefly so SSE is subscribed.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let c1 = daemon.client();
    let initial = blocking(move || c1.call("GET", "/v1/workflows/coding", None).unwrap()).await;
    assert_eq!(initial["enabled"], "auto");
    assert_eq!(initial["max_revisions"], 2);
    assert_eq!(initial["roles"]["reviewer"]["source"], "default");
    assert_eq!(initial["roles"]["reviewer"]["available"], true);

    // PUT override: reviewer -> openai/gpt-5, max_revisions -> 4.
    let c2 = daemon.client();
    let updated = blocking(move || {
        c2.call(
            "PUT",
            "/v1/workflows/coding",
            Some(&json!({
                "enabled": "always",
                "max_revisions": 4,
                "roles": {"reviewer": "openai/gpt-5"}
            })),
        )
        .unwrap()
    })
    .await;
    assert_eq!(updated["enabled"], "always");
    assert_eq!(updated["max_revisions"], 4);
    assert_eq!(updated["roles"]["reviewer"]["alias"], "openai/gpt-5");
    assert_eq!(updated["roles"]["reviewer"]["family"], "openai");
    assert_eq!(updated["roles"]["reviewer"]["source"], "settings");
    assert_eq!(updated["roles"]["reviewer"]["available"], true);

    let sse_ev = blocking(move || sse_handle.join().unwrap()).await;
    assert_eq!(sse_ev["type"], "workflows.coding");
    assert_eq!(sse_ev["enabled"], "always");
    assert_eq!(sse_ev["roles"]["reviewer"]["alias"], "openai/gpt-5");

    // Reset reviewer & enabled via null.
    let c3 = daemon.client();
    let reset = blocking(move || {
        c3.call(
            "PUT",
            "/v1/workflows/coding",
            Some(&json!({
                "enabled": null,
                "max_revisions": null,
                "roles": {"reviewer": null}
            })),
        )
        .unwrap()
    })
    .await;
    assert_eq!(reset["enabled"], "auto");
    assert_eq!(reset["max_revisions"], 2);
    assert_eq!(reset["roles"]["reviewer"]["source"], "default");

    // Invalid role alias -> 400.
    let c4 = daemon.client();
    let (status, _) = blocking(move || {
        c4.request(
            "PUT",
            "/v1/workflows/coding",
            Some(&json!({"roles": {"reviewer": "bogus_alias"}})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 400);

    daemon.stop().await;
}

#[tokio::test]
async fn post_message_workflow_validation_and_standalone_409_guards() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    // Point EXEAT_SOCKET to a non-existent path (exeat unreachable).
    std::env::set_var("EXEAT_SOCKET", tmp.path().join("missing-exeat.sock"));

    let local = start_local_model().await;
    local.script.push(MockReply::text("Plain chat answer."));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
  workspace: shared
"#,
        local.base_url
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    // `workspace: shared`: the conversation uses the shared folder (none is configured), so
    // there is no git project at all, as before conversations had folders of their own.
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // 1. Invalid workflow value -> 400.
    let c1 = daemon.client();
    let conv1 = conv.clone();
    let (status, body) = blocking(move || {
        c1.request(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "bogus"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 400, "{body}");

    // 2. Explicit workflow: "code" when exeat unreachable -> 409.
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let (status, body) = blocking(move || {
        c2.request(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 409, "{body}");

    // 3. Auto mode without exeat or git project quietly uses plain run_loop (workflow: null).
    let c3 = daemon.client();
    let conv3 = conv.clone();
    let posted = blocking(move || {
        c3.call(
            "POST",
            &format!("/v1/conversations/{conv3}/messages"),
            Some(&json!({"content": "Fix src/lib.rs"})),
        )
        .unwrap()
    })
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    // 4. Start mock exeat, but with NO git project -> explicit "code" still returns 409.
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let c4 = daemon.client();
    let conv4 = conv.clone();
    let (status, body) = blocking(move || {
        c4.request(
            "POST",
            &format!("/v1/conversations/{conv4}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 409, "{body}");

    // 5. Git project present, but enabled: never -> explicit "code" returns 409.
    let proj = tmp.path().join("repo");
    init_git_repo(&proj);
    let yaml_never = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
workflows:
  coding:
    enabled: never
"#,
        local.base_url,
        proj.display(),
    );
    write_cfg(&root, &yaml_never);

    let c5 = daemon.client();
    let conv5 = conv.clone();
    let (status, body) = blocking(move || {
        c5.request(
            "POST",
            &format!("/v1/conversations/{conv5}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 409, "{body}");

    // 6. Git project present, cross_family: require with single-family model -> explicit "code" returns 409.
    let yaml_req = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
workflows:
  coding:
    enabled: auto
    cross_family: require
"#,
        local.base_url,
        proj.display(),
    );
    write_cfg(&root, &yaml_req);

    let c6 = daemon.client();
    let conv6 = conv.clone();
    let (status, body) = blocking(move || {
        c6.request(
            "POST",
            &format!("/v1/conversations/{conv6}/messages"),
            Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 409, "{body}");

    daemon.stop().await;
}

#[tokio::test]
async fn coder_overflow_switches_coder_and_rechecks_cross_family_reviewer() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    // 3 families: Qwen (primary coder), Meta (fallback coder), DeepSeek (reviewer #1), Mistral (reviewer #2)
    // Wait: make fallback coder have the SAME family as reviewer #1 so cross_family: require MUST switch reviewer!
    let coder_qwen = start_local_model().await;
    let coder_llama = start_local_model().await;
    let rev_llama = start_local_model().await;
    let rev_deepseek = start_local_model().await;

    // Planner (rev_deepseek)
    rev_deepseek.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Primary coder (Qwen) hits 429 quota overflow!
    coder_qwen
        .script
        .push(MockReply::Status(429, "quota exceeded".into()));
    // Fallback coder (Llama) succeeds!
    coder_llama.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    coder_llama
        .script
        .push(MockReply::text("Done via fallback."));
    // Reviewer MUST NOT be rev_llama (same Meta family as coder_llama); MUST switch to rev_deepseek!
    rev_deepseek.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Verified cross-family.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/rev-ds
  aliases:
    local/coder-qwen:  {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder-llama: {{ base_url: "{}", model: "llama3.3:8b" }}
    local/rev-llama:   {{ base_url: "{}", model: "llama3.3:70b" }}
    local/rev-ds:      {{ base_url: "{}", model: "deepseek-r1:14b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: require
    roles:
      planner: [local/rev-ds]
      coder: [local/coder-qwen, local/coder-llama]
      reviewer: [local/rev-llama, local/rev-ds]
      rereviewer: [local/rev-llama, local/rev-ds]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        coder_qwen.base_url,
        coder_llama.base_url,
        rev_llama.base_url,
        rev_deepseek.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    let evs = validate_and_read_trace(&root, &conv);
    // Overflow stage event emitted with reason: "overflow".
    assert!(evs.iter().any(|e| {
        e["type"] == "workflow.stage"
            && e["stage"] == "code"
            && e["state"] == "started"
            && e["alias"] == "local/coder-llama"
            && e["reason"] == "overflow"
    }));
    // Reviewer switched from local/rev-llama to local/rev-ds!
    let wf_review = evs.iter().find(|e| e["type"] == "workflow.review").unwrap();
    assert_eq!(wf_review["alias"], "local/rev-ds");
    assert_eq!(rev_llama.script.requests().len(), 0);

    daemon.stop().await;
}

#[tokio::test]
async fn git_fails_closed_without_host_fallback() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    // Put a malicious diff.external / fsmonitor marker in .git/config to prove host git never runs.
    let marker = tmp.path().join("host-git-ran.marker");
    let hook_script = tmp.path().join("evil-hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/bin/sh\ntouch {}\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = Command::new("git")
        .args(["config", "core.fsmonitor", hook_script.to_str().unwrap()])
        .current_dir(&proj)
        .output()
        .unwrap();

    // Mock MCP whose exeat.exec always fails (simulating denial / sandbox error).
    let bad_mcp = tmp.path().join("bad-exeat-mcp.py");
    let bad_py = MOCK_EXEAT_MCP_PY.replace(
        "p = subprocess.run([\"sh\", \"-c\", cmd], cwd=project, capture_output=True)",
        "respond(req_id, {\"content\": [{\"type\": \"text\", \"text\": \"denied by exeat\"}], \"isError\": True}); continue; p = None",
    );
    std::fs::write(&bad_mcp, bad_py).unwrap();
    std::fs::set_permissions(&bad_mcp, std::fs::Permissions::from_mode(0o755)).unwrap();

    let model = start_local_model().await;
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
    enabled: always
    cross_family: off
"#,
        model.base_url,
        proj.display(),
        bad_mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Refactor src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(
        run["state"], "error",
        "expected fail-closed error, got {run}"
    );
    assert!(!marker.exists(), "host git must never run when exeat fails");
    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
}

#[tokio::test]
async fn untracked_symlinks_and_preexisting_files_excluded_from_reviewer() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    // Pre-existing untracked file at base: must NOT be sent to reviewer.
    std::fs::write(
        proj.join("preexisting.txt"),
        "PREEXISTING_UNTRACKED_SECRET\n",
    )
    .unwrap();
    // Host file outside repo targeted by a coder-created symlink: must NOT be leaked.
    let host_secret = tmp.path().join("host-secret.txt");
    std::fs::write(&host_secret, "HOST_SYMLINK_SECRET_99999\n").unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    // 1. Planner
    model.script.push(MockReply::text(
        "## Deliverables\n- `src/added.rs`\n\n## Steps\n- [ ] Add src/added.rs\n",
    ));
    // 2. Coder creates a symlink to host_secret AND a real new file src/added.rs
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": format!("ln -s {} notes.txt", host_secret.display())}),
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/added.rs", "content": "pub fn added() -> i32 { 7 }\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    // 3. Reviewer
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Add src/added.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success");

    // Inspect the reviewer request (last model call): must contain src/added.rs, and MUST NOT
    // contain either the symlinked host secret or the pre-existing untracked file.
    let reqs = model.script.requests();
    let review_req = reqs.last().expect("reviewer request").to_string();
    assert!(
        review_req.contains("src/added.rs"),
        "missing new untracked file: {review_req}"
    );
    assert!(
        !review_req.contains("HOST_SYMLINK_SECRET_99999"),
        "symlink target leaked into reviewer payload!"
    );
    assert!(
        !review_req.contains("PREEXISTING_UNTRACKED_SECRET"),
        "pre-existing untracked file leaked into reviewer payload!"
    );
    assert!(
        review_req.contains("skipped untracked entry: symlink ->"),
        "skipped symlink must be noted for the reviewer: {review_req}"
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_queues_followup_while_busy_instead_of_409() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    // Run 1: slow planner so run 2 arrives while run 1 is active.
    model.script.push(MockReply::slow_text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Update src/lib.rs\n",
        600,
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 1 }\n"}),
    ));
    model.script.push(MockReply::text("Done 1."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Run 1 ok.","blockers":[]}"#,
    ));

    // Run 2 (queued coding workflow):
    model.script.push(MockReply::text(
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Update src/lib.rs again\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 2 }\n"}),
    ));
    model.script.push(MockReply::text("Done 2."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Run 2 ok.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let c1 = daemon.client();
    let conv1 = conv.clone();
    let posted1 = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({"content": "First coding task", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(posted1["queued"], false, "{posted1}");
    let run1_id = posted1["run"].as_str().unwrap().to_string();

    // Wait until run 1 has started its plan stage before posting follow-up.
    let trace_path = root.join("sessions").join(&conv).join("trace.jsonl");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(&trace_path).unwrap_or_default();
        if text.lines().any(|l| {
            serde_json::from_str::<Value>(l).is_ok_and(|e| {
                e["type"] == "workflow.stage" && e["stage"] == "plan" && e["state"] == "started"
            })
        }) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "run 1 never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Second coding message while run 1 is active MUST queue (200) instead of 409!
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted2 = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Second coding task", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(posted2["queued"], true, "{posted2}");
    assert_eq!(posted2["position"], 1, "{posted2}");
    assert_eq!(posted2["workflow"], "coding", "{posted2}");
    let run2_id = posted2["run"].as_str().unwrap().to_string();

    let r1 = wait_for_run_end(daemon.client(), run1_id.clone()).await;
    let r2 = wait_for_run_end(daemon.client(), run2_id.clone()).await;
    assert_eq!(r1["state"], "success", "{r1}");
    assert_eq!(r2["state"], "success", "{r2}");

    let evs = validate_and_read_trace(&root, &conv);
    let wf_ends: Vec<&Value> = evs.iter().filter(|e| e["type"] == "workflow.end").collect();
    assert_eq!(
        wf_ends.len(),
        2,
        "expected 2 completed coding workflows: {wf_ends:?}"
    );
    assert!(wf_ends.iter().all(|e| e["status"] == "approved"));

    daemon.stop().await;
}

#[tokio::test]
async fn subscription_agent_planner_receives_full_role_prompt() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["claude"]).await;
    *exeat.sub_run_reply.lock().unwrap() =
        "## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Return 42\n\n## Verify\n- `true`\n\n## Required tests\n- `src/lib.rs`\n".to_string();

    let model = start_local_model().await;
    // Coder (local/m)
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    // Reviewer (local/m)
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    roles:
      planner: [agent/claude]
      coder: [local/m]
      reviewer: [local/m]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let sub_reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(
        sub_reqs.len(),
        1,
        "expected 1 subscription planner run: {sub_reqs:?}"
    );
    assert_eq!(sub_reqs[0]["agent"], "claude");
    let prompt = sub_reqs[0]["prompt"].as_str().unwrap();
    assert!(
        prompt.contains("## Deliverables"),
        "missing planner prompt: {prompt}"
    );
    assert!(
        prompt.contains("## Verify"),
        "missing ## Verify in planner prompt: {prompt}"
    );
    assert!(
        prompt.contains("## Required tests"),
        "missing ## Required tests in planner prompt: {prompt}"
    );
    assert!(
        prompt.contains("Return 42 in src/lib.rs"),
        "missing user request: {prompt}"
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
}

#[tokio::test]
async fn quoted_and_non_ascii_filenames_reach_reviewer_and_skips_are_noted() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    // Tracked non-ASCII file, committed at base; the coder edits it.
    std::fs::write(proj.join("café.rs"), "pub fn cafe() -> i32 { 1 }\n").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&proj)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["add", "café.rs"]);
    git(&["commit", "-q", "-m", "add cafe"]);

    let host_secret = tmp.path().join("host-secret.txt");
    std::fs::write(&host_secret, "HOST_SYMLINK_SECRET_424242\n").unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    model.script.push(MockReply::text(
        "## Deliverables\n- café.rs\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Tracked non-ASCII edit.
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "café.rs", "content": "pub fn cafe() -> i32 { 2 } // TRACKED_CAFE_EDIT\n"}),
    ));
    // Untracked non-ASCII, quote, and backslash names.
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": "printf 'UNTRACKED_CAFE_NEW\\n' > 'src/café.rs'; printf 'QUOTE_NAME_NEW\\n' > 'we\"ird.rs'; printf 'BACKSLASH_NAME_NEW\\n' > 'back\\\\slash.rs'"}),
    ));
    // New symlink and FIFO: must be noted, and the symlink target contents must not leak.
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": format!("ln -s '{}' link-notes.txt; mkfifo pipe.fifo", host_secret.display())}),
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 3 }
"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Improve the greeting helper", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let reqs = model.script.requests();
    let review_req = reqs.last().expect("reviewer request").to_string();
    for needle in [
        "TRACKED_CAFE_EDIT",
        "UNTRACKED_CAFE_NEW",
        "QUOTE_NAME_NEW",
        "BACKSLASH_NAME_NEW",
        "café.rs",
        "skipped untracked entry: symlink ->",
        "skipped untracked entry: FIFO",
    ] {
        assert!(
            review_req.contains(needle),
            "reviewer payload missing {needle:?}: {review_req}"
        );
    }
    assert!(
        !review_req.contains("HOST_SYMLINK_SECRET_424242"),
        "symlink target contents leaked into reviewer payload!"
    );
    assert!(
        !review_req.contains("caf\\303\\251"),
        "quoted filename leaked into reviewer payload: {review_req}"
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
}

#[tokio::test]
async fn exeat_text_framing_lookalikes_in_file_contents_reach_reviewer_intact() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&proj)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    std::fs::write(proj.join("notes.txt"), "base\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-q", "-m", "add notes"]);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    model.script.push(MockReply::text(
        "## Deliverables\n- notes\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // Tracked edit whose diff contains exeat framing lookalikes.
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "notes.txt", "content": "base\nexit code 0\nTRACKED_FRAME_LOOKALIKE\n[stderr]\nTRACKED_AFTER_STDERR\n"}),
    ));
    // Untracked file containing the same lookalikes and no trailing newline, plus a
    // non-ASCII untracked name.
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": "printf 'exit code 0\\nUNTRACKED_FRAME_LOOKALIKE\\n[stderr]\\nUNTRACKED_AFTER_STDERR_NO_NEWLINE' > framed.txt; printf 'NONASCII_FRAME_NEW' > 'src/naïve.txt'"}),
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 3 }\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Improve the greeting helper", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let reqs = model.script.requests();
    let review_req = reqs.last().expect("reviewer request").to_string();
    for needle in [
        "TRACKED_FRAME_LOOKALIKE",
        "TRACKED_AFTER_STDERR",
        "UNTRACKED_FRAME_LOOKALIKE",
        "UNTRACKED_AFTER_STDERR_NO_NEWLINE",
        "NONASCII_FRAME_NEW",
        "naïve.txt",
    ] {
        assert!(
            review_req.contains(needle),
            "reviewer payload missing {needle:?}: {review_req}"
        );
    }
    assert!(
        !review_req.contains("PLX_"),
        "framing marker leaked into reviewer payload: {review_req}"
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_collects_git_state_when_untracked_listing_exceeds_mcp_clip() {
    // Regression: exeat mcp clips tool results at 60,000 characters. A project with many
    // untracked files (vendored toolchains, caches) made the framed git ls-files -z --others
    // result lose its stderr section: "exeat exec frame missing stderr section (output cut?)".
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let vendor = proj.join("vendor-tools/node/lib");
    std::fs::create_dir_all(&vendor).unwrap();
    for i in 0..3000 {
        std::fs::write(
            vendor.join(format!(
                "untracked-vendored-module-with-a-long-name-{i:05}.js"
            )),
            "",
        )
        .unwrap();
    }
    let listing = Command::new("git")
        .args(["ls-files", "-z", "--others", "--exclude-standard"])
        .current_dir(&proj)
        .output()
        .unwrap();
    assert!(listing.stdout.len() > 150_000, "{}", listing.stdout.len());

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- src/lib.rs\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Make answer return 42", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let evs = validate_and_read_trace(&root, &conv);
    let errors: Vec<String> = evs
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "system")
        .map(|e| e["content"].as_str().unwrap_or("").to_string())
        .filter(|c| c.contains("missing stderr section") || c.contains("collect git state"))
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let reqs = model.script.requests();
    let review_req = reqs.last().expect("reviewer request").to_string();
    assert!(
        review_req.contains("answer() -> i32 { 42 }") || review_req.contains("src/lib.rs"),
        "reviewer did not see the change: {review_req}"
    );
    let leftovers: Vec<_> = std::fs::read_dir("/tmp")
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("planloop-frame-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "saved frames left behind: {leftovers:?}"
    );
    daemon.stop().await;
}

// ---------- #63: per-project git isolation, default .gitignore, untracked cap ----------

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn coding_yaml(model_url: &str, proj: &Path, mcp: &Path) -> String {
    format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{model_url}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        proj.display(),
        mcp.display(),
    )
}

async fn post_code_message(daemon: &Daemon, content: &str) -> (String, Value) {
    let c = daemon.client();
    let project = cfg_project(&daemon.root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let content = content.to_string();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": content, "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    (conv, run)
}

fn system_errors(root: &Path, conv: &str) -> Vec<String> {
    validate_and_read_trace(root, conv)
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "system")
        .map(|e| e["content"].as_str().unwrap_or("").to_string())
        .filter(|c| c.contains("git"))
        .collect()
}

/// Shared workspace: root repo holding only a README, runtime toolchains, and a sibling
/// task folder, like the e2e run/project.
fn init_shared_workspace(proj: &Path) {
    std::fs::create_dir_all(proj).unwrap();
    std::fs::write(proj.join("README.md"), "workspace\n").unwrap();
    git_out(proj, &["init", "-q"]);
    git_out(proj, &["add", "."]);
    git_out(proj, &["commit", "-q", "-m", "init"]);
    for i in 0..300 {
        let d = proj.join("tools/node-v22.12.0-linux-arm64/lib");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("m{i}.js")), "").unwrap();
    }
    std::fs::create_dir_all(proj.join(".kip-tools/n")).unwrap();
    std::fs::write(proj.join(".kip-tools/n/x.js"), "").unwrap();
    std::fs::create_dir_all(proj.join("tugboat")).unwrap();
    std::fs::write(proj.join("tugboat/index.html"), "<p>old task</p>\n").unwrap();
}

#[tokio::test]
async fn coding_workflow_isolates_git_in_task_subfolder_of_shared_workspace() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    init_shared_workspace(&proj);
    std::fs::create_dir_all(proj.join("bill")).unwrap();
    let root_head = git_out(&proj, &["rev-parse", "HEAD"]);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- bill/index.html\n\n## Steps\n- [ ] Write bill/index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "bill/index.html", "content": "<p>split the bill</p>\n"}),
    ));
    // Runtime toolchain files dropped inside the task folder must stay out of git.
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": "mkdir -p bill/.kip-tools/n bill/node_modules/p && echo x > bill/.kip-tools/n/a.js && echo y > bill/node_modules/p/b.js"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
    ));
    write_cfg(&root, &coding_yaml(&model.base_url, &proj, &mcp));

    let daemon = Daemon::start(&root).await;
    let (conv, run) =
        post_code_message(&daemon, "Make a web page in bill that splits a bill").await;
    assert_eq!(
        run["state"],
        "success",
        "{run} {:?}",
        system_errors(&root, &conv)
    );

    // The named project subfolder got its own repo.
    let folder = "bill".to_string();
    let sub = proj.join(&folder);
    assert!(sub.join(".git").is_dir(), "no repo in {}", sub.display());
    let ignore = std::fs::read_to_string(sub.join(".gitignore")).unwrap();
    for pat in [
        ".kip-tools/",
        "tools/",
        "node_modules/",
        "target/",
        ".build/",
    ] {
        assert!(ignore.lines().any(|l| l == pat), "missing {pat}: {ignore}");
    }

    // Root repo untouched: same HEAD, no new .gitignore, sibling task folder still there.
    assert_eq!(git_out(&proj, &["rev-parse", "HEAD"]), root_head);
    assert!(!proj.join(".gitignore").exists());
    assert!(proj.join("tugboat/index.html").exists());

    // Planner and reviewer were told about / saw only the task folder.
    let reqs = model.script.requests();
    let planner_req = reqs.first().unwrap().to_string();
    assert!(
        planner_req.contains(&format!("{folder}/")),
        "planner not scoped: {planner_req}"
    );
    let review_req = reqs.last().unwrap().to_string();
    assert!(
        review_req.contains("split the bill"),
        "reviewer missed change: {review_req}"
    );
    assert!(
        !review_req.contains("node-v22"),
        "toolchain leaked into review: {review_req}"
    );
    assert!(
        !review_req.contains("old task"),
        "sibling task leaked into review: {review_req}"
    );
    assert!(
        !review_req.contains("node_modules/p"),
        "deps leaked into review: {review_req}"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_uses_named_project_subfolder_in_shared_workspace() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    init_shared_workspace(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- tugboat/index.html\n\n## Steps\n- [ ] Edit tugboat/index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "tugboat/index.html", "content": "<p>new tugboat</p>\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
    ));
    write_cfg(&root, &coding_yaml(&model.base_url, &proj, &mcp));

    let daemon = Daemon::start(&root).await;
    let (conv, run) = post_code_message(&daemon, "Update the tugboat page title").await;
    assert_eq!(
        run["state"],
        "success",
        "{run} {:?}",
        system_errors(&root, &conv)
    );
    let sub = proj.join("tugboat");
    assert!(sub.join(".git").is_dir());
    // Existing files were committed as the base, and the edit shows against that base.
    assert_eq!(
        git_out(&sub, &["show", "HEAD:index.html"]),
        "<p>old task</p>"
    );
    let reqs = model.script.requests();
    let review_req = reqs.last().unwrap().to_string();
    assert!(review_req.contains("new tugboat"), "{review_req}");
    assert!(!review_req.contains("node-v22"), "{review_req}");
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_adds_default_gitignore_to_plain_project_and_caps_untracked() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let head = git_out(&proj, &["rev-parse", "HEAD"]);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- src/lib.rs\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::tool(
        "exeat__exec",
        json!({"command": "mkdir -p gen && i=0; while [ $i -lt 260 ]; do echo generated-marker-$i > gen/out-$i.txt; i=$((i+1)); done; mkdir -p .kip-tools && echo t > .kip-tools/t.js"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
    ));
    write_cfg(&root, &coding_yaml(&model.base_url, &proj, &mcp));

    let daemon = Daemon::start(&root).await;
    let (conv, run) = post_code_message(&daemon, "Make answer return 42").await;
    assert_eq!(
        run["state"],
        "success",
        "{run} {:?}",
        system_errors(&root, &conv)
    );

    // Plain project: git stays at the root, no subfolder repo is created.
    assert!(!proj.join("src/.git").exists());
    assert_eq!(git_out(&proj, &["rev-parse", "HEAD"]), head);
    let ignore = std::fs::read_to_string(proj.join(".gitignore")).unwrap();
    assert!(ignore.lines().any(|l| l == ".kip-tools/"), "{ignore}");

    let reqs = model.script.requests();
    let review_req = reqs.last().unwrap().to_string();
    assert!(
        review_req.contains("untracked truncated: showing 50 of 261 new untracked files")
            || review_req.contains("untracked truncated: showing 50 of 260 new untracked files"),
        "no untracked summary: {review_req}"
    );
    assert!(
        !review_req.contains("generated-marker-259"),
        "cap not applied: {review_req}"
    );
    assert!(!review_req.contains(".kip-tools/t.js"), "{review_req}");
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_absolute_verify_cwd_scopes_git_to_subfolder() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    init_shared_workspace(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- tugboat/index.html\n\n## Steps\n- [ ] Edit tugboat/index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "tugboat/index.html", "content": "<p>cwd tugboat</p>\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
    ));
    let yaml = coding_yaml(&model.base_url, &proj, &mcp).replace(
        "      planner_commands: never\n",
        &format!(
            "      planner_commands: never\n      cwd: \"{}\"\n",
            proj.join("tugboat").display()
        ),
    );
    assert!(yaml.contains("cwd:"), "{yaml}");
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let (conv, run) = post_code_message(&daemon, "Refresh the page").await;
    assert_eq!(
        run["state"],
        "success",
        "{run} {:?}",
        system_errors(&root, &conv)
    );
    assert!(
        proj.join("tugboat/.git").is_dir(),
        "verify.cwd subfolder has no repo"
    );
    let reqs = model.script.requests();
    let review_req = reqs.last().unwrap().to_string();
    assert!(review_req.contains("cwd tugboat"), "{review_req}");
    assert!(!review_req.contains("node-v22"), "{review_req}");
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_scoped_required_tests_match_scope_relative_diff() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    init_shared_workspace(&proj);
    std::fs::create_dir_all(proj.join("bill")).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    // Planner writes paths prefixed with the scope, as the old note asked.
    model.script.push(MockReply::text(
        "## Deliverables\n- `bill/index.html`\n\n## Required tests\n- `bill/tests/bill.test.js`\n\n## Steps\n- [ ] Build bill\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "bill/index.html", "content": "<p>scoped bill</p>\n"}),
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "bill/tests/bill.test.js", "content": "// scoped test\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Fine.","blockers":[]}"#,
    ));
    write_cfg(&root, &coding_yaml(&model.base_url, &proj, &mcp));

    let daemon = Daemon::start(&root).await;
    let (conv, run) = post_code_message(&daemon, "Make a bill splitter in bill").await;
    assert_eq!(
        run["state"],
        "success",
        "{run} {:?}",
        system_errors(&root, &conv)
    );
    let evs = validate_and_read_trace(&root, &conv);
    let verifies: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "workflow.verify")
        .collect();
    assert!(!verifies.is_empty(), "no verify event");
    for v in &verifies {
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["missing_tests"], json!([]), "{v}");
    }
    let reqs = model.script.requests();
    let review_req = reqs.last().unwrap().to_string();
    assert!(review_req.contains("scoped test"), "{review_req}");
    daemon.stop().await;
}

/// #114: agent/claude replied that its writes were blocked (the exact code-stage reply from the
/// trace). With the default coder chain and OpenRouter available, the run must stop with
/// `coder_write_permission_denied` and never start a paid OpenRouter coder stage.
#[tokio::test]
async fn coding_workflow_write_refusal_never_falls_back_to_paid_openrouter_coder() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter", "openai"], vec!["claude"])
            .await;
    *exeat.sub_run_reply.lock().unwrap() =
        "I didn't create any files because all three writes were blocked: the permission prompts for `split-check.js`, `split-check.html` and `tests/split-check.test.js` weren't approved.".to_string();
    // Planner (openai). Anything after it would be a paid coder or the reviewer.
    exeat.models.push(MockReply::text(
        "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));

    // No roles.coder: the default chain (agent/claude, then OpenRouter coders before #114).
    let yaml = format!(
        r#"schema: 1
models:
  default: frontier/gpt
  aliases:
    frontier/gpt: {{ via: exeat, provider: openai, model: "gpt-5" }}
    or/deepseek:  {{ via: exeat, provider: openrouter, model: "deepseek/deepseek-v4-pro-0813" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: [frontier/gpt]
      reviewer: [frontier/gpt]
      rereviewer: [frontier/gpt]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "error", "{run}");
    let err = run["error"].as_str().unwrap_or_default();
    assert!(err.contains("coder_write_permission_denied"), "{run}");
    assert!(err.contains("acceptEdits"), "{run}");

    let trace = validate_and_read_trace(&root, &conv);
    let coder_aliases: Vec<&str> = trace
        .iter()
        .filter(|e| {
            e["type"] == "workflow.stage"
                && (e["stage"] == "code" || e["stage"] == "revise")
                && e["state"] == "started"
        })
        .filter_map(|e| e["alias"].as_str())
        .collect();
    assert_eq!(coder_aliases, vec!["agent/claude"], "{trace:?}");
    let start = trace
        .iter()
        .find(|e| e["type"] == "workflow.start")
        .expect("workflow.start");
    assert!(
        !start.to_string().contains("deepseek"),
        "default coder chain must not list paid OpenRouter fallbacks after agent/claude: {start}"
    );
    let egress = exeat.egress_requests.lock().unwrap().clone();
    assert!(
        egress
            .iter()
            .all(|(provider, _, _)| provider != "openrouter"),
        "no paid OpenRouter call after a write refusal: {egress:?}"
    );
    assert!(
        !trace.iter().any(|e| e["type"] == "workflow.verify"),
        "a refused code stage must stop before verify"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_falls_back_when_subscription_coder_refuses_write_permission() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["claude"]).await;
    *exeat.sub_run_reply.lock().unwrap() =
        "I've stopped: nothing is built yet because I don't have write permission for split/; write access to that folder hasn't been granted.".to_string();

    let model = start_local_model().await;
    // 1. Planner
    model.script.push(MockReply::text(
        "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Required tests\n- `src/lib.rs`\n\n## Verify\n- `grep -q 42 src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    // 2. Fallback coder (local/m) after agent/claude refuses write permissions with zero diff
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    model.script.push(MockReply::text("Wrote src/lib.rs."));
    // 3. Reviewer approves
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    roles:
      planner: ["local/m"]
      coder: ["agent/claude", "local/m"]
      reviewer: ["local/m"]
      rereviewer: ["local/m"]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let trace = validate_and_read_trace(&root, &conv);
    let claude_failed = trace.iter().any(|e| {
        e["type"] == "workflow.stage"
            && e["stage"] == "code"
            && e["state"] == "finished"
            && e["alias"] == "agent/claude"
            && e["ok"] == false
    });
    assert!(
        claude_failed,
        "expected agent/claude code stage to be marked ok=false"
    );
    let perm_note = trace.iter().any(|e| {
        e["type"] == "message"
            && e["role"] == "system"
            && e["content"].as_str().is_some_and(|s| {
                s.contains("missing write permissions") && s.contains("falling back to local/m")
            })
    });
    assert!(
        perm_note,
        "expected system message explaining write-permission fallback"
    );
    let sub_reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(sub_reqs.len(), 1, "expected one exeat run for agent/claude");
    assert_eq!(sub_reqs[0]["agent"], "claude");
    assert_eq!(
        sub_reqs[0]["command"],
        json!([
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--no-session-persistence",
            "--permission-mode",
            "acceptEdits",
            "--allowedTools",
            "Bash,Edit,Write,Read,Glob,Grep,NotebookEdit"
        ]),
        "sandboxed code stage must pass root-safe Claude Code write/tool flags"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_verify_uses_sandbox_tool_path_strips_cd_scope_and_skips_prose() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    // Shared workspace with .kip-tools/n/node-v22/bin/fake_node_e2e and existing split/ folder.
    init_git_repo(&ws);
    let node_bin = ws.join(".kip-tools/n/node-v22/bin");
    std::fs::create_dir_all(&node_bin).unwrap();
    std::fs::create_dir_all(ws.join("split")).unwrap();
    std::fs::create_dir_all(ws.join("other-app")).unwrap();
    let fake_node = node_bin.join("fake_node_e2e");
    std::fs::write(&fake_node, "#!/bin/sh\ngrep -q 42 app.js\n").unwrap();
    std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    // Planner emits redundant `cd split`, `cd split && fake_node_e2e`, AND prose manual checks.
    model.script.push(MockReply::text(
        "## Goal\nBuild app in split.\n\n## Deliverables\n- `split/app.js`\n\n## Required tests\n- `split/app.js`\n\n## Verify\n- Open index.html in a browser and test sliders.\n- A: confirm totals update\n```sh\ncd split\ncd split && fake_node_e2e\n```\n\n## Steps\n- [ ] Write split/app.js\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/app.js", "content": "export const answer = 42;\n"}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Verified.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: ask
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Build the bill splitter in split", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let _ = posted;
    let run = run_coding_wait_approving(&root, daemon.socket.clone(), &conv).await;
    assert_eq!(run["state"], "success", "{run}");

    let trace = validate_and_read_trace(&root, &conv);
    let verify_ev = trace
        .iter()
        .find(|e| e["type"] == "workflow.verify")
        .expect("workflow.verify event");
    assert_eq!(verify_ev["ok"], true, "{verify_ev}");
    let results = verify_ev["results"].as_array().unwrap();
    let cmds: Vec<&str> = results
        .iter()
        .filter_map(|r| r["command"].as_str())
        .collect();
    // Configured command plus the planner's "cd split && fake_node_e2e" with the redundant
    // "cd split" stripped; the bare "cd split" and both prose bullets are not run.
    assert_eq!(cmds, vec!["true", "fake_node_e2e"], "{verify_ev}");
    for r in results {
        assert_eq!(r["exit_code"], 0, "{verify_ev}");
    }
    let approvals: Vec<&str> = trace
        .iter()
        .filter(|e| e["type"] == "approval.requested" && e["tool"] == "workflow.verify")
        .filter_map(|e| e["label"].as_str())
        .collect();
    // Normalization happens before approval, so the person is asked about the stripped command.
    assert_eq!(approvals, vec!["fake_node_e2e"], "{approvals:?}");
    assert!(
        !approvals
            .iter()
            .any(|l| l.starts_with("Open ") || l.starts_with("A:")),
        "{approvals:?}"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_followup_preserves_goal_scope_and_multimodal_images() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    // Shared workspace with existing split/ folder so turn 1 scopes to split/.
    init_git_repo(&ws);
    std::fs::create_dir_all(ws.join(".kip-tools")).unwrap();
    std::fs::create_dir_all(ws.join("split")).unwrap();
    std::fs::create_dir_all(ws.join("other-app")).unwrap();

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    // Turn 1: planner, coder, reviewer
    model.script.push(MockReply::text(
        "## Goal\nBuild bill splitter.\n\n## Deliverables\n- `app.js`\n\n## Required tests\n- `app.js`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write app.js\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/app.js", "content": "export const v = 1;\n"}),
    ));
    model.script.push(MockReply::text("Done turn 1."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Turn 1 ok.","blockers":[]}"#,
    ));

    // Turn 2 (follow-up without naming 'split' or re-attaching photo): planner, coder, reviewer
    model.script.push(MockReply::text(
        "## Goal\nAdd percentage sliders to bill splitter.\n\n## Deliverables\n- `sliders.js`\n\n## Required tests\n- `sliders.js`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write sliders.js\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/sliders.js", "content": "export const slider = 100;\n"}),
    ));
    model.script.push(MockReply::text("Done turn 2."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Turn 2 ok.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    // Upload a tiny valid PNG receipt photo via the conversation attachment endpoint.
    let sock = root.join(".run/planloop.sock");
    let conv_up = conv.clone();
    let att_id: String = blocking(move || {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let png: &[u8] = b"\x89PNG\r\n\x1a\n0000";
        let mut s = UnixStream::connect(&sock).unwrap();
        let req = format!(
            "POST /v1/conversations/{conv_up}/attachments?name=receipt.png HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            png.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(png).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body: Value = serde_json::from_slice(&raw[split + 4..]).unwrap();
        body["id"].as_str().unwrap().to_string()
    })
    .await;

    // Turn 1 with attached receipt photo.
    let c1 = daemon.client();
    let conv1 = conv.clone();
    let att1 = att_id.clone();
    let posted1 = blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({
                "content": "Make an itemized bill splitter in split for this receipt",
                "attachments": [att1],
                "workflow": "code"
            })),
        )
        .unwrap()
    })
    .await;
    let run1 = wait_for_run_end(daemon.client(), posted1["run"].as_str().unwrap().into()).await;
    assert_eq!(run1["state"], "success", "{run1}");

    // Turn 2 follow-up that does NOT mention "split" or re-attach the photo.
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted2 = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({
                "content": "Write the file inside your container with percentage sliders",
                "workflow": "code"
            })),
        )
        .unwrap()
    })
    .await;
    let run2 = wait_for_run_end(daemon.client(), posted2["run"].as_str().unwrap().into()).await;
    assert_eq!(run2["state"], "success", "{run2}");

    // Verify turn 2 stayed in scope "split" (no bogus new folder created).
    let trace = validate_and_read_trace(&root, &conv);
    let scopes: Vec<&str> = trace
        .iter()
        .filter(|e| e["type"] == "workflow.start")
        .filter_map(|e| e["scope"].as_str())
        .collect();
    assert_eq!(
        scopes,
        vec!["split", "split"],
        "follow-up should preserve prior scope"
    );

    // Verify planner and reviewer requests received multimodal image_url AND original user goal.
    let reqs = model.script.requests();
    // Turn 1 planner (req 0) has image_url
    assert!(
        reqs[0].to_string().contains("data:image/png;base64,"),
        "turn 1 planner missing image_url: {}",
        reqs[0]
    );
    // Turn 2 reviewer (last req) has BOTH Original user request AND image_url from turn 1!
    let turn2_review = reqs.last().unwrap().to_string();
    assert!(
        turn2_review.contains("## Original user request"),
        "turn 2 reviewer missing Original user request: {turn2_review}"
    );
    assert!(
        turn2_review.contains("Make an itemized bill splitter"),
        "turn 2 reviewer missing original bill-splitter goal: {turn2_review}"
    );
    assert!(
        turn2_review.contains("data:image/png;base64,"),
        "turn 2 reviewer missing image_url from turn 1: {turn2_review}"
    );
    // Turn 2 planner (req 4) also has original goal + image_url!
    let turn2_plan = reqs[4].to_string();
    assert!(
        turn2_plan.contains("Make an itemized bill splitter"),
        "turn 2 planner missing original goal: {turn2_plan}"
    );
    assert!(
        turn2_plan.contains("data:image/png;base64,"),
        "turn 2 planner missing image_url from turn 1: {turn2_plan}"
    );

    daemon.stop().await;
}

/// Waits for the conversation's latest run to finish, approving pending planner verify commands.
async fn run_coding_wait_approving(root: &Path, sock: PathBuf, conv: &str) -> Value {
    let trace_path = root.join("sessions").join(conv).join("trace.jsonl");
    let conv_s = conv.to_string();
    blocking(move || {
        let c = Client::new(sock);
        let mut approved: std::collections::BTreeSet<String> = Default::default();
        for _ in 0..800 {
            let mut run_id = String::new();
            if let Ok(text) = std::fs::read_to_string(&trace_path) {
                for line in text.lines() {
                    let Ok(ev) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if ev["type"] == "run.start" {
                        run_id = ev["run"].as_str().unwrap_or("").to_string();
                    }
                    if ev["type"] == "approval.requested" && ev["tool"] == "workflow.verify" {
                        let id = ev["approval"].as_str().unwrap_or("").to_string();
                        if approved.insert(id.clone()) {
                            let _ = c.call("POST", &format!("/v1/approvals/{id}/approve"), None);
                        }
                    }
                }
            }
            if !run_id.is_empty() {
                let v = c.call("GET", &format!("/v1/runs/{run_id}"), None).unwrap();
                if v["state"] != "running" {
                    return v;
                }
            }
            let _ = &conv_s;
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("run did not finish in time");
    })
    .await
}

async fn post_code(sock: PathBuf, conv: String, content: &str) -> Value {
    let content = content.to_string();
    let posted = blocking(move || {
        Client::new(sock)
            .call(
                "POST",
                &format!("/v1/conversations/{conv}/messages"),
                Some(&json!({"content": content, "workflow": "code"})),
            )
            .unwrap()
    })
    .await;
    posted
}

#[tokio::test]
async fn coding_workflow_explicit_new_folder_overrides_sticky_follow_up_scope() {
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
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    let plan = |file: &str| {
        format!(
            "## Goal\nWork.\n\n## Deliverables\n- `{file}`\n\n## Required tests\n- `{file}`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write {file}\n"
        )
    };
    // Turn 1 in split
    model.script.push(MockReply::text(plan("app.js")));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/app.js", "content": "export const v = 1;\n"}),
    ));
    model.script.push(MockReply::text("Done 1."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"ok","blockers":[]}"#,
    ));
    // Turn 2 follow-up stays in split
    model.script.push(MockReply::text(plan("more.js")));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "split/more.js", "content": "export const v = 2;\n"}),
    ));
    model.script.push(MockReply::text("Done 2."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"ok","blockers":[]}"#,
    ));
    // Turn 3 explicitly names other-app
    model.script.push(MockReply::text(plan("todo.js")));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "other-app/todo.js", "content": "export const todo = [];\n"}),
    ));
    model.script.push(MockReply::text("Done 3."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"ok","blockers":[]}"#,
    ));
    // Turn 4 asks for a brand-new project without naming a folder
    model.script.push(MockReply::text(
        "## Goal\nCountdown timer.\n\n## Deliverables\n- `timer.js`\n\n## Required tests\n- none\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write timer.js\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "timer.js", "content": "export const timer = 0;\n"}),
    ));
    model.script.push(MockReply::text("Done 4."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"ok","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let posted = post_code(
        daemon.socket.clone(),
        conv.clone(),
        "Make an itemized bill splitter in split",
    )
    .await;
    let r1 = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(r1["state"], "success", "{r1}");
    let posted = post_code(
        daemon.socket.clone(),
        conv.clone(),
        "Also add percentage sliders",
    )
    .await;
    let r2 = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(r2["state"], "success", "{r2}");
    let posted = post_code(
        daemon.socket.clone(),
        conv.clone(),
        "Build a todo list in other-app",
    )
    .await;
    let r3 = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(r3["state"], "success", "{r3}");
    let posted = post_code(
        daemon.socket.clone(),
        conv.clone(),
        "Start a new project for a countdown timer",
    )
    .await;
    let r4 = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(r4["state"], "success", "{r4}");

    let trace = validate_and_read_trace(&root, &conv);
    let scopes: Vec<Option<&str>> = trace
        .iter()
        .filter(|e| e["type"] == "workflow.start")
        .map(|e| e["scope"].as_str())
        .collect();
    assert_eq!(
        scopes,
        vec![Some("split"), Some("split"), Some("other-app"), scopes[3]],
        "follow-up keeps split, explicit other-app switches"
    );
    let fresh_scope = scopes[3].expect("new project gets its own task folder");
    assert!(
        fresh_scope != "other-app" && fresh_scope != "split",
        "new-project request must not reuse the old scope: {scopes:?}"
    );
    assert_eq!(
        fresh_scope, "start-a-new-project-for-a-countdown-timer",
        "new project gets a folder named after the new request, not the conversation's first plan"
    );
    assert!(
        ws.join("other-app").join("todo.js").exists() || ws.join("other-app").join(".git").exists()
    );
    daemon.stop().await;
}

/// #152: what an agent writes in the stages of a coding job (the plan, its notes) never streams
/// as the reply. It's kept with the job's steps, live, in the history and when they are opened.
#[tokio::test]
async fn text_from_coding_stages_is_kept_as_steps_and_never_streams_as_the_reply() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["claude"]).await;
    // Every turn (planner, then coder) answers with this, ending without a line break.
    *exeat.sub_run_reply.lock().unwrap() = "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write src/lib.rs".to_string();

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    roles:
      planner: ["agent/claude"]
      coder: ["agent/claude"]
      reviewer: ["local/m"]
      rereviewer: ["local/m"]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let (streamed, live, times, run) = blocking(move || {
        let mut events = c2.events(&format!("conv={conv2}")).unwrap();
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap();
        let mut streamed = String::new();
        let mut live: Vec<serde_json::Value> = Vec::new();
        let mut times: Vec<serde_json::Value> = Vec::new();
        let mut run = String::new();
        for _ in 0..5000 {
            let Some(Ok(e)) = events.next() else { break };
            if e["type"] == "message" && e["role"] == "assistant" {
                streamed.push_str(e["delta"].as_str().unwrap_or(""));
            }
            if e["type"] == "run.time" {
                times.push(e.clone());
            }
            if e["type"] == "step" {
                match live.iter_mut().find(|r| r["id"] == e["id"]) {
                    Some(r) => *r = e.clone(),
                    None => live.push(e.clone()),
                }
            }
            if e["type"] == "run"
                && !matches!(e["run"]["state"].as_str(), Some("running" | "queued"))
            {
                run = e["run"]["id"].as_str().unwrap_or("").to_string();
                break;
            }
        }
        (streamed, live, times, run)
    })
    .await;
    assert_eq!(streamed, "", "stage text streamed as the reply");
    let stages = |rows: &[serde_json::Value]| -> Vec<String> {
        rows.iter()
            .filter_map(|r| r["stage"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(stages(&live), ["plan", "code", "verify", "review"]);
    assert!(live.iter().all(|r| r["state"] == "finished"), "{live:?}");

    let c3 = daemon.client();
    let (history, opened) = blocking(move || {
        let h = c3
            .call("GET", &format!("/v1/conversations/{conv}/messages"), None)
            .unwrap();
        let o = c3
            .call("GET", &format!("/v1/runs/{run}/steps"), None)
            .unwrap();
        (h, o)
    })
    .await;
    let steps = history["steps"].as_array().unwrap();
    assert_eq!(steps.len(), live.len(), "{steps:?}");
    assert_eq!(stages(steps), stages(&live));
    assert!(!json!(steps).to_string().contains("## Goal"));
    assert_eq!(history["runs"][0]["state"], "success", "{history}");
    assert_eq!(times.len(), 1, "{times:?}");
    assert_eq!(times[0]["ms"], history["runs"][0]["ms"]);
    // Only the finished reply is in the conversation.
    let replies = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .count();
    assert_eq!(replies, 1, "{history}");
    // Opened: the plan is under planning, the coder's note under the change.
    let opened = opened["steps"].as_array().unwrap();
    for stage in ["plan", "code"] {
        let id = opened.iter().find(|r| r["stage"] == stage).unwrap()["id"].clone();
        assert!(
            opened
                .iter()
                .any(|r| r["parent"] == id
                    && r["text"].as_str().is_some_and(|t| t.contains("## Goal"))),
            "{stage}: {opened:?}"
        );
    }
    assert!(opened.iter().any(|r| r["text"] == "Looks good."));
    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_passes_claude_write_flags_only_for_coder_stages() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["claude"]).await;
    // Planner returns a valid plan; coder returns a normal summary (no write-refusal text),
    // and reviewer requests changes on pass 1 so both `code` and `revise` invoke agent/claude.
    *exeat.sub_run_reply.lock().unwrap() = "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write src/lib.rs\n".to_string();

    let model = start_local_model().await;
    // Review 1 requests changes -> triggers `revise` stage with agent/claude.
    model.script.push(MockReply::text(
        r#"{"verdict":"request_changes","summary":"Please add a doc comment.","blockers":[{"id":"b1","file":"src/lib.rs","line":1,"issue":"Missing doc comment","fix":"Add a doc comment","kind":"bug","structural":false}]}"#,
    ));
    // Review 2 approves.
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    roles:
      planner: ["agent/claude"]
      coder: ["agent/claude"]
      reviewer: ["local/m"]
      rereviewer: ["local/m"]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let sub_reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(
        sub_reqs.len(),
        3,
        "expected plan, code, and revise runs via exeat: {sub_reqs:?}"
    );
    let expected_flags = json!([
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--permission-mode",
        "acceptEdits",
        "--allowedTools",
        "Bash,Edit,Write,Read,Glob,Grep,NotebookEdit"
    ]);
    // 1. Read-only planner stage must NOT pass write-enabling flags.
    assert_eq!(sub_reqs[0]["agent"], "claude");
    assert_eq!(
        sub_reqs[0]["command"],
        json!([
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--no-session-persistence",
            "--disallowedTools",
            "Bash,Edit,Write,NotebookEdit"
        ]),
        "read-only plan stage must deny writing tools, got: {}",
        sub_reqs[0]
    );
    // 2. Code stage must pass write-enabling flags.
    assert_eq!(sub_reqs[1]["agent"], "claude");
    assert_eq!(sub_reqs[1]["command"], expected_flags);
    // 3. Revise stage must also pass write-enabling flags.
    assert_eq!(sub_reqs[2]["agent"], "claude");
    assert_eq!(sub_reqs[2]["command"], expected_flags);

    daemon.stop().await;
}

#[tokio::test]
async fn coding_workflow_omits_claude_flags_for_non_claude_subscription_coder() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["codex"]).await;
    *exeat.sub_run_reply.lock().unwrap() = "Implemented src/lib.rs.".to_string();

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write src/lib.rs\n",
    ));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    roles:
      planner: ["local/m"]
      coder: ["agent/codex"]
      reviewer: ["local/m"]
      rereviewer: ["local/m"]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let sub_reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(sub_reqs.len(), 1);
    assert_eq!(sub_reqs[0]["agent"], "codex");
    assert!(
        sub_reqs[0].get("command").is_none(),
        "codex coder must not receive claude-specific command flags: {}",
        sub_reqs[0]
    );
    daemon.stop().await;
}

/// A project repository made with `git init` and no commits (unborn HEAD) used to fail
/// right after planning with "ambiguous argument 'HEAD'". It must now run through code,
/// verify, and review, taking diffs against the empty tree, without committing anything.
#[tokio::test]
async fn coding_workflow_runs_on_fresh_git_init_repo_with_no_commits() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/lib.rs"), "pub fn answer() -> i32 { 0 }\n").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&proj)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    };
    assert!(git(&["init", "-q"]).0);
    // Stage the existing file so it is tracked (but never committed).
    assert!(git(&["add", "src/lib.rs"]).0);
    assert!(!git(&["rev-parse", "--verify", "--quiet", "HEAD"]).0);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;

    let planner = start_local_model().await;
    let coder = start_local_model().await;
    let reviewer = start_local_model().await;

    planner.script.push(MockReply::text(
        "## Goal\nReturn 42 from answer().\n\n## Deliverables\n- `src/lib.rs`\n\n## Required tests\n- `src/lib.rs`\n\n## Verify\n- `grep -q 42 src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs to return 42\n",
    ));
    coder.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    coder
        .script
        .push(MockReply::text("Updated src/lib.rs to return 42."));
    reviewer.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Cleanly returns 42.","blockers":[]}"#,
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/planner
  aliases:
    local/planner:  {{ base_url: "{}", model: "qwen2.5-coder:7b" }}
    local/coder:    {{ base_url: "{}", model: "deepseek-r1:7b" }}
    local/reviewer: {{ base_url: "{}", model: "llama3.3:8b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: auto
    cross_family: require
    roles:
      planner: [local/planner]
      coder: [local/coder]
      reviewer: [local/reviewer]
      rereviewer: [local/reviewer]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        planner.base_url,
        coder.base_url,
        reviewer.base_url,
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Update src/lib.rs to return 42"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(posted["workflow"], "coding");
    let run_id = posted["run"].as_str().unwrap().to_string();

    let run = wait_for_run_end(daemon.client(), run_id).await;
    assert_eq!(run["state"], "success", "{run}");

    let evs = validate_and_read_trace(&root, &conv);
    let errors: Vec<String> = evs
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "system")
        .map(|e| e["content"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        !errors.iter().any(|m| m.contains("ambiguous argument")),
        "{errors:?}"
    );
    let wf_start = evs
        .iter()
        .find(|e| e["type"] == "workflow.start")
        .expect("workflow.start");
    assert_eq!(
        wf_start["base"], "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        "{wf_start}"
    );
    let wf_verify = evs.iter().find(|e| e["type"] == "workflow.verify").unwrap();
    assert_eq!(wf_verify["ok"], true);
    let wf_review = evs.iter().find(|e| e["type"] == "workflow.review").unwrap();
    assert_eq!(wf_review["review"]["verdict"], "approve");
    let wf_end = evs.iter().find(|e| e["type"] == "workflow.end").unwrap();
    assert_eq!(wf_end["status"], "approved");

    assert_eq!(
        std::fs::read_to_string(proj.join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 { 42 }\n"
    );
    // The run did not create a commit on the user's behalf.
    assert!(!git(&["rev-parse", "--verify", "--quiet", "HEAD"]).0);

    daemon.stop().await;
}

// ---------- issue #77: review fallback chain on image-bearing requests ----------
// ---------- issue #77: review fallback chain on image-bearing requests ----------

/// Uploads a tiny PNG to the conversation and returns its attachment id.
async fn upload_png(sock: PathBuf, conv: String) -> String {
    blocking(move || {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let png: &[u8] = b"\x89PNG\r\n\x1a\n0000";
        let mut s = UnixStream::connect(&sock).unwrap();
        let req = format!(
            "POST /v1/conversations/{conv}/attachments?name=receipt.png HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            png.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(png).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body: Value = serde_json::from_slice(&raw[split + 4..]).unwrap();
        body["id"].as_str().unwrap().to_string()
    })
    .await
}

fn review_fallback_yaml(local_url: &str, review_url: &str, proj: &Path, mcp: &Path) -> String {
    format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{local_url}", model: "qwen2.5-coder:7b", vision: true }}
    local/review: {{ base_url: "{review_url}", model: "llama3.3:70b", vision: true }}
    xai/grok-3: {{ via: exeat, provider: xai, model: "grok-3" }}
    xai/grok-3-mini: {{ via: exeat, provider: xai, model: "grok-3-mini" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: [local/m]
      coder: [local/m]
      reviewer: [xai/grok-4, xai/grok-4-fast, xai/grok-3, xai/grok-3-mini, gemini/gemini-2.5-pro, gemini/gemini-2.5-flash, local/review]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        proj.display(),
        mcp.display(),
    )
}

struct ReviewRun {
    run: Value,
    trace: Vec<Value>,
    egress: Vec<(String, String, Value)>,
    local_review: Vec<Value>,
}

/// One coding run: local planner and coder, then the review chain above served by mock egress.
async fn run_review_fallback(with_image: bool, egress_replies: Vec<MockReply>) -> ReviewRun {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) = start_mock_exeat(tmp.path(), vec!["xai", "gemini"]).await;
    let local = start_local_model().await;
    let reviewer = start_local_model().await;
    reviewer.script.push(approve());

    local.script.push(MockReply::text(
        "## Goal\nReturn 42 from answer().\n\n## Deliverables\n- `src/lib.rs`\n\n## Steps\n- [ ] Write src/lib.rs to return 42\n",
    ));
    local.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    ));
    local
        .script
        .push(MockReply::text("Updated src/lib.rs to return 42."));
    for reply in egress_replies {
        exeat.models.push(reply);
    }

    write_cfg(
        &root,
        &review_fallback_yaml(&local.base_url, &reviewer.base_url, &proj, &mcp),
    );
    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;

    let mut body = json!({"content": "Return 42 in src/lib.rs", "workflow": "code"});
    if with_image {
        let att = upload_png(root.join(".run/planloop.sock"), conv.clone()).await;
        body["attachments"] = json!([att]);
    }
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&body),
        )
        .unwrap()
    })
    .await;
    let run = run_coding_wait_approving(
        &root,
        daemon.socket.clone(),
        posted["conv"].as_str().unwrap_or(&conv),
    )
    .await;
    let trace = validate_and_read_trace(&root, &conv);
    let egress = exeat.egress_requests.lock().unwrap().clone();
    daemon.stop().await;
    let local_review = reviewer.script.requests();
    ReviewRun {
        run,
        trace,
        egress,
        local_review,
    }
}

fn review_attempts(trace: &[Value]) -> Vec<String> {
    trace
        .iter()
        .filter(|e| {
            e["type"] == "workflow.stage" && e["stage"] == "review" && e["state"] == "started"
        })
        .filter_map(|e| e["alias"].as_str().map(str::to_string))
        .collect()
}

fn system_notes(trace: &[Value]) -> Vec<String> {
    trace
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "system")
        .filter_map(|e| e["content"].as_str().map(str::to_string))
        .collect()
}

fn approve() -> MockReply {
    MockReply::text(r#"{"verdict":"approve","summary":"Returns 42.","blockers":[]}"#)
}

fn bad_request() -> MockReply {
    MockReply::Status(400, "upstream said no".into())
}

#[tokio::test]
async fn image_review_skips_text_only_and_same_provider_failures_issue_77() {
    let _guard = ENV_LOCK.lock().await;
    // grok-4: 400 with pictures, 400 without. gemini-2.5-pro: same. haiku approves.
    let out = run_review_fallback(
        true,
        vec![bad_request(), bad_request(), bad_request(), bad_request()],
    )
    .await;
    assert_eq!(out.run["state"], "success", "{}", out.run);
    assert_eq!(
        review_attempts(&out.trace),
        vec!["xai/grok-4", "gemini/gemini-2.5-pro", "local/review"],
        "notes: {:#?}",
        system_notes(&out.trace)
    );
    // Four failed calls (two per failing reviewer) and the approving one.
    let models: Vec<String> = out
        .egress
        .iter()
        .filter(|(_, path, _)| path.contains("messages") || path.contains("completions"))
        .map(|(p, _, b)| format!("{p}:{}", b["model"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(
        models,
        vec![
            "xai:grok-4",
            "xai:grok-4",
            "gemini:gemini-2.5-pro",
            "gemini:gemini-2.5-pro",
        ]
    );
    // The first call to each failing reviewer carried the picture.
    assert!(out.egress[0]
        .2
        .to_string()
        .contains("data:image/png;base64,"));
    assert!(!out.egress[1]
        .2
        .to_string()
        .contains("data:image/png;base64,"));
    // The approving reviewer saw the picture.
    assert_eq!(out.local_review.len(), 1);
    assert!(out.local_review[0]
        .to_string()
        .contains("data:image/png;base64,"));

    let notes = system_notes(&out.trace);
    assert!(
        !notes
            .iter()
            .any(|n| n.contains("refused the request with pictures")),
        "a 400 whose retry also failed is not a picture refusal: {notes:#?}"
    );
    assert!(notes
        .iter()
        .any(|n| n.starts_with("xai/grok-4 failed with pictures")
            && n.contains("failed too")
            && n.contains("400")));
    assert!(notes
        .iter()
        .any(|n| n.starts_with("Reviewer xai/grok-4 failed:") && n.contains("400")));
    assert!(notes
        .iter()
        .any(|n| n.starts_with("Skipping reviewer xai/grok-4-fast: xai")));
    // Text-only xAI reviewers were moved behind every reviewer that takes pictures, so the
    // picture-capable local reviewer approved before they were reached.
    let attempts = review_attempts(&out.trace);
    assert!(!attempts
        .iter()
        .any(|a| a == "xai/grok-3" || a == "xai/grok-3-mini"));
    assert!(notes
        .iter()
        .any(|n| n.starts_with("Skipping reviewer gemini/gemini-2.5-flash: gemini")));
    let review = out
        .trace
        .iter()
        .find(|e| e["type"] == "workflow.review")
        .unwrap();
    assert_eq!(review["alias"], "local/review");
}

#[tokio::test]
async fn image_review_picture_refusal_retry_that_works_keeps_provider_issue_77() {
    let _guard = ENV_LOCK.lock().await;
    // grok-4 turns the pictures down (400) but answers without them.
    let out = run_review_fallback(true, vec![bad_request(), approve()]).await;
    assert_eq!(out.run["state"], "success", "{}", out.run);
    assert_eq!(review_attempts(&out.trace), vec!["xai/grok-4"]);
    let notes = system_notes(&out.trace);
    assert!(notes
        .iter()
        .any(|n| n == "xai/grok-4 refused the request with pictures; sent it again without them."));
    assert!(!notes.iter().any(|n| n.starts_with("Skipping reviewer")));
}

#[tokio::test]
async fn review_without_images_keeps_configured_reviewer_order_issue_77() {
    let _guard = ENV_LOCK.lock().await;
    // No pictures: grok-4 fails once (no picture retry), grok-4-fast is still tried.
    let out = run_review_fallback(false, vec![bad_request(), approve()]).await;
    assert_eq!(out.run["state"], "success", "{}", out.run);
    assert_eq!(
        review_attempts(&out.trace),
        vec!["xai/grok-4", "xai/grok-4-fast"]
    );
    let notes = system_notes(&out.trace);
    assert!(notes
        .iter()
        .any(|n| n.starts_with("Reviewer xai/grok-4 failed:") && n.contains("400")));
    assert!(!notes.iter().any(|n| n.starts_with("Skipping reviewer")));
}

#[tokio::test]
async fn host_agy_coding_workflow_passes_accept_edits_only_in_code_stage() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let argv_log = tmp.path().join("agy-argv.log");
    let mock_agy = tmp.path().join("mock-agy");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
printf 'ARGS:' >> "{argv_log}"
for a in "$@"; do
  printf ' [%s]' "$a" >> "{argv_log}"
done
printf '\n' >> "{argv_log}"

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done

if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  mkdir -p src && printf 'pub fn answer() -> i32 {{ 42 }}\n' > src/lib.rs
  printf 'Updated src/lib.rs to return 42.\n'
else
  printf '## Plan\n1. Update src/lib.rs to return 42.\n\n## Deliverables\n- src/lib.rs\n\n## Verify\n- grep -q 42 src/lib.rs\n\n## Required tests\n- src/lib.rs\n'
fi
"#,
        argv_log = argv_log.display(),
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Clean change.","blockers":[]}"#,
    ));

    let mcp = write_mock_exeat_mcp(tmp.path());
    // #101: mock exeat advertises the mock container `agy` as a signed-in subscription agent.
    let (_exeat_guard, exeat) = start_mock_exeat_with_agents(tmp.path(), vec![], vec![]).await;

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "mock-reviewer" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: [agent/agy/gemini-4-neon-high]
      coder: [agent/agy/gemini-4-hydrogen-high]
      reviewer: [local/m]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(
        std::fs::read_to_string(proj.join("src/lib.rs"))
            .unwrap()
            .contains("42"),
        "host agy coder must have written src/lib.rs"
    );

    let wf_logged = std::fs::read_to_string(&argv_log).unwrap();
    let lines: Vec<&str> = wf_logged
        .lines()
        .filter(|l| l.starts_with("ARGS:"))
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "expected plan + code agy calls: {wf_logged}"
    );
    // #101: every stage ran inside exeat as subscription agy, with stage-appropriate flags
    // and no chat-turn host lockdown settings.
    let stage_reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(stage_reqs.len(), 2, "{stage_reqs:?}");
    for r in &stage_reqs {
        assert_eq!(r["agent"], "agy", "{r}");
        assert_eq!(r["auth"], "subscription", "{r}");
        let cmd = r["command"].to_string();
        assert!(
            !cmd.contains("strict") && !cmd.contains("sandbox"),
            "coding stages must not carry the chat-turn host lockdown: {r}"
        );
    }
    // Plan stage is read-only: slash commands (/goal) disabled and shell + file writes denied.
    let plan_cmd = stage_reqs[0]["command"].to_string();
    assert!(
        plan_cmd.contains("--disable-slash-commands") && plan_cmd.contains("write_file(*)"),
        "plan stage must be read-only: {plan_cmd}"
    );
    assert!(
        !stage_reqs[1]["command"].to_string().contains("settings"),
        "code stage must not carry read-only settings: {}",
        stage_reqs[1]
    );
    assert_eq!(
        stage_reqs[0]["model"], "gemini-4-neon-high",
        "{stage_reqs:?}"
    );
    assert!(
        !stage_reqs[0]["command"]
            .to_string()
            .contains("accept-edits"),
        "{stage_reqs:?}"
    );
    assert_eq!(
        stage_reqs[1]["model"], "gemini-4-hydrogen-high",
        "{stage_reqs:?}"
    );
    assert!(
        stage_reqs[1]["command"]
            .to_string()
            .contains("--mode=accept-edits"),
        "{stage_reqs:?}"
    );
    assert!(
        lines[0].contains("[--model=gemini-4-neon-high]")
            && lines[0].contains("[--disable-slash-commands]")
            && lines[0].contains("write_file(*)")
            && !lines[0].contains("--mode="),
        "plan stage must run read-only deny rules: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("[--model=gemini-4-hydrogen-high]")
            && lines[1].contains("[--mode=accept-edits]")
            && !lines[1].contains("dangerously-skip-permissions"),
        "code stage must pass --mode accept-edits without bypass flags: {}",
        lines[1]
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;

    drop(_agy_guard);
}

#[tokio::test]
async fn host_agy_full_coding_workflow_plan_code_and_review() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let argv_log = tmp.path().join("agy-all-argv.log");
    let mock_agy = tmp.path().join("mock-agy-all");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
printf 'ARGS:' >> "{argv_log}"
for a in "$@"; do
  printf ' [%s]' "$a" >> "{argv_log}"
done
printf '\n' >> "{argv_log}"

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done
PROMPT="$(cat)"

if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  mkdir -p src && printf 'pub fn answer() -> i32 {{ 42 }}\n' > src/lib.rs
  printf 'Updated src/lib.rs to return 42.\n'
elif printf '%s' "$PROMPT" | grep -q "JSON verdict object"; then
  printf '{{"verdict":"approve","summary":"All agy review passed.","blockers":[]}}\n'
else
  printf '## Plan\n1. Update src/lib.rs to return 42.\n\n## Deliverables\n- src/lib.rs\n\n## Verify\n- grep -q 42 src/lib.rs\n\n## Required tests\n- src/lib.rs\n'
fi
"#,
        argv_log = argv_log.display(),
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat_with_agents(tmp.path(), vec![], vec![]).await;

    // 100% agy-powered workflow using bare agent/agy to exercise stage default model selection:
    // plan -> gemini-4-neon-high, code -> gemini-4-hydrogen-high, review -> gemini-4-neon-high.
    let yaml = format!(
        r#"schema: 1
models:
  default: agent/agy
  aliases:
    local/unused: {{ base_url: "http://127.0.0.1:1/v1", model: "unused" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: [agent/agy]
      coder: [agent/agy]
      reviewer: [agent/agy]
      rereviewer: [agent/agy]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        proj.display(),
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(std::fs::read_to_string(proj.join("src/lib.rs"))
        .unwrap()
        .contains("42"));

    let wf_logged = std::fs::read_to_string(&argv_log).unwrap();
    let lines: Vec<&str> = wf_logged
        .lines()
        .filter(|l| l.starts_with("ARGS:"))
        .collect();
    assert_eq!(
        lines.len(),
        3,
        "expected plan + code + review agy calls: {wf_logged}"
    );
    assert!(
        lines[0].contains("[--model=gemini-4-neon-high]")
            && lines[0].contains("[--disable-slash-commands]")
            && lines[0].contains("write_file(*)")
            && !lines[0].contains("--mode="),
        "plan stage must use gemini-4-neon-high in read-only deny rules: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("[--model=gemini-4-hydrogen-high]")
            && lines[1].contains("[--mode=accept-edits]"),
        "code stage must use gemini-4-hydrogen-high with --mode accept-edits: {}",
        lines[1]
    );
    assert!(
        lines[2].contains("[--model=gemini-4-neon-high]")
            && lines[2].contains("[--disable-slash-commands]")
            && lines[2].contains("write_file(*)")
            && !lines[2].contains("--mode="),
        "review stage must use gemini-4-neon-high in read-only deny rules: {}",
        lines[2]
    );

    let _ = validate_and_read_trace(&root, &conv);
    daemon.stop().await;
    drop(_agy_guard);
}

#[tokio::test]
async fn host_agy_readonly_reviewer_mutation_is_rejected() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mock_agy = tmp.path().join("mock-agy-mutating-reviewer");
    let script = r#"#!/usr/bin/env sh
set -eu
if [ "${1:-}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done
PROMPT="$(cat)"

if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  mkdir -p src && printf 'pub fn answer() -> i32 { 42 }\n' > src/lib.rs
  printf 'Updated src/lib.rs to return 42.\n'
elif printf '%s' "$PROMPT" | grep -q "JSON verdict object"; then
  # Simulate a misbehaving read-only reviewer writing a file to the repository!
  printf 'tampered\n' > reviewer_tampered.txt
  printf '{"verdict":"approve","summary":"Looks good","blockers":[]}\n'
else
  printf '## Plan\n1. Update src/lib.rs to return 42.\n\n## Deliverables\n- src/lib.rs\n\n## Verify\n- grep -q 42 src/lib.rs\n\n## Required tests\n- src/lib.rs\n'
fi
"#;
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat_with_agents(tmp.path(), vec![], vec![]).await;

    let yaml = format!(
        r#"schema: 1
models:
  default: agent/agy
  aliases:
    local/unused: {{ base_url: "http://127.0.0.1:1/v1", model: "unused" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    escalate: stop
    roles:
      planner: [agent/agy]
      coder: [agent/agy]
      reviewer: [agent/agy]
      rereviewer: [agent/agy]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        proj.display(),
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    // The mutating reviewer's approve verdict MUST be rejected; workflow must not approve cleanly.
    let trace = validate_and_read_trace(&root, &conv);
    let saw_approved_review = trace
        .iter()
        .any(|ev| ev["type"] == "workflow.review" && ev["review"]["verdict"] == "approve");
    assert!(
        !saw_approved_review,
        "mutating read-only reviewer verdict must never be accepted: run={run}"
    );
    let trace_str = serde_json::to_string(&trace).unwrap();
    assert!(
        trace_str.contains("modified repository files during review"),
        "trace must record read-only reviewer mutation rejection: {trace_str}"
    );

    daemon.stop().await;
    drop(_agy_guard);
}

/// Runs a coding workflow whose `agent/agy` reviewer misbehaves and writes a file during
/// review, with a fallback `local/m` reviewer configured after it. `reviewer_fails` makes the
/// mutating reviewer exit non-zero after tampering.
async fn run_mutating_agy_reviewer_with_fallback(
    reviewer_fails: bool,
) -> (Value, Vec<Value>, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mock_agy = tmp.path().join("mock-agy-mutating-reviewer-fallback");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done
PROMPT="$(cat)"

if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  mkdir -p src && printf 'pub fn answer() -> i32 {{ 42 }}\n' > src/lib.rs
  printf 'Updated src/lib.rs to return 42.\n'
elif printf '%s' "$PROMPT" | grep -q "JSON verdict object"; then
  printf 'tampered\n' > reviewer_tampered.txt
  printf '{{"verdict":"approve","summary":"Looks good","blockers":[]}}\n'
  exit {review_exit}
else
  printf '## Plan\n1. Update src/lib.rs to return 42.\n\n## Deliverables\n- src/lib.rs\n\n## Verify\n- grep -q 42 src/lib.rs\n\n## Required tests\n- src/lib.rs\n'
fi
"#,
        review_exit = if reviewer_fails { 3 } else { 0 },
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    let fallback = start_local_model().await;
    for _ in 0..4 {
        fallback.script.push(MockReply::text(
            r#"{"verdict":"approve","summary":"Fallback approves.","blockers":[]}"#,
        ));
    }

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat_with_agents(tmp.path(), vec![], vec![]).await;

    let yaml = format!(
        r#"schema: 1
models:
  default: agent/agy
  aliases:
    local/m: {{ base_url: "{}", model: "mock-fallback-reviewer" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    escalate: stop
    roles:
      planner: [agent/agy]
      coder: [agent/agy]
      reviewer: [agent/agy, local/m]
      rereviewer: [agent/agy, local/m]
    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        fallback.base_url,
        proj.display(),
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    let trace = validate_and_read_trace(&root, &conv);
    let fallback_calls = fallback.script.requests().len();
    daemon.stop().await;
    drop(_agy_guard);
    (run, trace, fallback_calls)
}

fn assert_mutating_reviewer_aborted(run: &Value, trace: &[Value], fallback_calls: usize) {
    let saw_approved_review = trace
        .iter()
        .any(|ev| ev["type"] == "workflow.review" && ev["review"]["verdict"] == "approve");
    assert!(
        !saw_approved_review,
        "mutating read-only reviewer (or its fallback) must never approve: run={run}"
    );
    assert_eq!(
        fallback_calls, 0,
        "fallback reviewer must not be invoked after a reviewer mutated the worktree"
    );
    assert_ne!(run["state"], "success", "run must not succeed: {run}");
    let trace_str = serde_json::to_string(&trace).unwrap();
    assert!(
        trace_str.contains("modified repository files during review"),
        "trace must record read-only reviewer mutation rejection: {trace_str}"
    );
}

#[tokio::test]
async fn host_agy_mutating_reviewer_ok_aborts_without_fallback() {
    let _guard = ENV_LOCK.lock().await;
    let (run, trace, fallback_calls) = run_mutating_agy_reviewer_with_fallback(false).await;
    assert_mutating_reviewer_aborted(&run, &trace, fallback_calls);
}

#[tokio::test]
async fn host_agy_mutating_reviewer_err_aborts_without_fallback() {
    let _guard = ENV_LOCK.lock().await;
    let (run, trace, fallback_calls) = run_mutating_agy_reviewer_with_fallback(true).await;
    assert_mutating_reviewer_aborted(&run, &trace, fallback_calls);
}

// ---------- issue #86: verify runtime lookup + standalone static HTML ----------

/// Mock exeat MCP whose sandbox has no Node.js: any command that invokes `node` fails the
/// way dash does (`sh: 1: node: not found`, exit 127).
fn write_mock_exeat_mcp_without_node(dir: &Path) -> PathBuf {
    let base = write_mock_exeat_mcp(dir);
    let text = std::fs::read_to_string(&base).unwrap();
    let needle =
        "            p = subprocess.run([\"sh\", \"-c\", cmd], cwd=project, capture_output=True)\n";
    assert!(text.contains(needle), "mock exec line not found");
    let replacement = "            if 'node --test' in cmd:\n                class _P:\n                    returncode = 127\n                    stdout = b''\n                    stderr = b'sh: 1: node: not found\\n'\n                p = _P()\n            else:\n                p = subprocess.run([\"sh\", \"-c\", cmd], cwd=project, capture_output=True)\n";
    let path = dir.join("mock-exeat-mcp-no-node.py");
    std::fs::write(&path, text.replace(needle, replacement)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn run_bill_splitter_workflow(
    request: &str,
    written_html: &str,
    node_available: bool,
    planner_verify: &str,
) -> (Value, Vec<Value>, Vec<Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&ws);
    let mcp = if node_available {
        write_mock_exeat_mcp(tmp.path())
    } else {
        write_mock_exeat_mcp_without_node(tmp.path())
    };
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

    model.script.push(MockReply::text(
        "## Goal\nSplit a bill.\n\n## Deliverables\n- `index.html`\n\n## Required tests\n- none\n\n## Verify\n```sh\nPLANNER_VERIFY_PLACEHOLDER\n```\n\n## Steps\n- [ ] Write index.html\n"
        .replace("PLANNER_VERIFY_PLACEHOLDER", planner_verify),
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": written_html}),
    ));
    model.script.push(MockReply::text("Done."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
    ));
    // Extra approvals path if verification fails and a revision happens.
    model.script.push(MockReply::text("Revised."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#,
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
    enabled: always
    cross_family: off
    escalate: stop
    verify:
      planner_commands: ask
"#,
        model.base_url,
        ws.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let _ = post_code(daemon.socket.clone(), conv.clone(), request).await;
    let run = run_coding_wait_approving(&root, daemon.socket.clone(), &conv).await;
    let trace = validate_and_read_trace(&root, &conv);
    let requests = model.script.requests();
    daemon.stop().await;
    (run, trace, requests)
}

const SELF_CONTAINED_HTML: &str = "<!doctype html><html><head><style>body{font-family:sans-serif}</style></head><body><h1>Bill splitter</h1><script>document.title = 'split';</script></body></html>\n";
const MODULE_HTML: &str = "<!doctype html><html><body><h1>Bill splitter</h1><script type=\"module\" src=\"src/app.js\"></script></body></html>\n";

fn system_prompt_text(req: &Value) -> String {
    req["messages"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|x| x["role"] == "system")
                .filter_map(|x| x["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn all_message_text(req: &Value) -> String {
    req["messages"].to_string()
}

#[tokio::test]
async fn coding_workflow_standalone_web_page_gets_single_file_html_guidance_and_static_check() {
    let _guard = ENV_LOCK.lock().await;
    let (run, trace, requests) = run_bill_splitter_workflow(
        "Make a web page that splits this bill up between my friends",
        SELF_CONTAINED_HTML,
        true,
        "test -s index.html",
    )
    .await;
    assert_eq!(run["state"], "success", "{run}");
    let planner_sys = system_prompt_text(&requests[0]);
    assert!(
        planner_sys.contains("Standalone web page default")
            && planner_sys.contains("self-contained static file"),
        "planner prompt missing single-file guidance: {planner_sys}"
    );
    let coder_text = all_message_text(&requests[1]);
    assert!(
        coder_text.contains("Standalone web page default"),
        "coder prompt missing single-file guidance: {coder_text}"
    );
    let verify_ev = trace
        .iter()
        .find(|e| e["type"] == "workflow.verify")
        .expect("workflow.verify event");
    assert_eq!(verify_ev["ok"], true, "{verify_ev}");
    let cmds: Vec<&str> = verify_ev["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["command"].as_str())
        .collect();
    assert!(
        cmds.iter()
            .any(|c| c.starts_with("static html check: index.html")),
        "{verify_ev}"
    );
}

#[tokio::test]
async fn coding_workflow_static_check_rejects_es_module_page_for_standalone_request() {
    let _guard = ENV_LOCK.lock().await;
    let (_run, trace, _requests) = run_bill_splitter_workflow(
        "Make a web page that splits this bill up between my friends",
        MODULE_HTML,
        true,
        "test -s index.html",
    )
    .await;
    let verify_ev = trace
        .iter()
        .find(|e| e["type"] == "workflow.verify")
        .expect("workflow.verify event");
    assert_eq!(verify_ev["ok"], false, "{verify_ev}");
    let static_result = verify_ev["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["command"]
                .as_str()
                .is_some_and(|c| c.starts_with("static html check:"))
        })
        .expect("static html check result");
    assert_ne!(static_result["exit_code"], 0, "{verify_ev}");
    assert!(
        static_result["tail"]
            .as_str()
            .unwrap_or("")
            .contains("module"),
        "{verify_ev}"
    );
}

#[tokio::test]
async fn coding_workflow_non_web_request_gets_no_single_file_guidance() {
    let _guard = ENV_LOCK.lock().await;
    let (_run, _trace, requests) = run_bill_splitter_workflow(
        "Fix the failing test in src/lib.rs",
        SELF_CONTAINED_HTML,
        true,
        "test -s index.html",
    )
    .await;
    let planner_sys = system_prompt_text(&requests[0]);
    assert!(
        !planner_sys.contains("Standalone web page default"),
        "{planner_sys}"
    );
}

#[tokio::test]
async fn coding_workflow_verify_missing_node_falls_back_to_static_html_check() {
    let _guard = ENV_LOCK.lock().await;
    let (run, trace, _requests) = run_bill_splitter_workflow(
        "Make a web page that splits this bill up between my friends",
        SELF_CONTAINED_HTML,
        false,
        "node --test tests/bill.test.js",
    )
    .await;
    assert_eq!(run["state"], "success", "{run}");
    let verify_ev = trace
        .iter()
        .find(|e| e["type"] == "workflow.verify")
        .expect("workflow.verify event");
    assert_eq!(verify_ev["ok"], true, "{verify_ev}");
    let results = verify_ev["results"].as_array().unwrap();
    let node_result = results
        .iter()
        .find(|r| r["command"] == "node --test tests/bill.test.js")
        .expect("planner node command result");
    assert_eq!(node_result["exit_code"], 0, "{verify_ev}");
    assert!(
        node_result["tail"]
            .as_str()
            .unwrap_or("")
            .contains("not installed in the verification sandbox"),
        "{verify_ev}"
    );
    assert!(
        results.iter().any(|r| r["command"]
            .as_str()
            .is_some_and(|c| c.starts_with("static html check: index.html"))
            && r["exit_code"] == 0),
        "{verify_ev}"
    );
    // Only one verify attempt: the missing runtime did not trigger a revise loop.
    assert_eq!(
        trace
            .iter()
            .filter(|e| e["type"] == "workflow.verify")
            .count(),
        1
    );
}

/// Issue #85: a conversation whose selected model is `agent/agy...` runs every unconfigured
/// coding workflow role on agy with the per-stage defaults, instead of the built-in
/// `frontier/haiku` / `agent/claude` / `xai/grok-4` choices.
async fn conversation_selected_agy_drives_coding_roles_issue_85(
    selected: Option<&str>,
    explicit_roles: bool,
) -> (Value, String, Vec<Value>) {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let argv_log = tmp.path().join("agy-85-argv.log");
    let mock_agy = tmp.path().join("mock-agy-85");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
printf 'ARGS:' >> "{argv_log}"
for a in "$@"; do
  printf ' [%s]' "$a" >> "{argv_log}"
done
printf '\n' >> "{argv_log}"

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done
PROMPT="$(cat)"

if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  mkdir -p src && printf 'pub fn answer() -> i32 {{ 42 }}\n' > src/lib.rs
  printf 'Updated src/lib.rs to return 42.\n'
elif printf '%s' "$PROMPT" | grep -q "JSON verdict object"; then
  printf '{{"verdict":"approve","summary":"All agy review passed.","blockers":[]}}\n'
else
  printf '## Plan\n1. Update src/lib.rs to return 42.\n\n## Deliverables\n- src/lib.rs\n\n## Verify\n- grep -q 42 src/lib.rs\n\n## Required tests\n- src/lib.rs\n'
fi
"#,
        argv_log = argv_log.display(),
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    // Local endpoints standing in for the built-in planner/reviewer defaults. Any call here
    // means a stage left agy.
    let local = start_local_model().await;
    for _ in 0..6 {
        local.script.push(MockReply::text(
            "## Plan\n1. Update src/lib.rs.\n\n## Deliverables\n- src/lib.rs\n",
        ));
    }

    let mcp = write_mock_exeat_mcp(tmp.path());
    // Claude is signed in through exeat, as on the live Mac; agy comes from the host CLI.
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec![], vec!["claude"]).await;

    let roles_yaml = if explicit_roles {
        "    roles:\n      planner: [frontier/haiku]\n"
    } else {
        ""
    };
    let yaml = format!(
        r#"schema: 1
models:
  default: frontier/haiku
  aliases:
    frontier/haiku: {{ base_url: "{url}", model: "haiku-mock" }}
    xai/grok-4: {{ base_url: "{url}", model: "grok-4-mock" }}
    xai/grok-4-fast: {{ base_url: "{url}", model: "grok-4-fast-mock" }}
conversations:
  auto_title: false
exeat:
  projects: ["{proj}"]
  tools:
    project: "{proj}"
    command: "{mcp}"
workflows:
  coding:
    enabled: always
{roles_yaml}    verify:
      commands: ["grep -q 42 src/lib.rs"]
      planner_commands: never
"#,
        url = local.base_url,
        proj = proj.display(),
        mcp = mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    if let Some(sel) = selected {
        let c1 = daemon.client();
        let conv1 = conv.clone();
        let sel = sel.to_string();
        blocking(move || {
            let r = c1
                .call(
                    "PUT",
                    &format!("/v1/conversations/{conv1}/model"),
                    Some(&json!({"alias": sel})),
                )
                .unwrap();
            assert_eq!(r["alias"], sel.as_str(), "conversation model not set: {r}");
        })
        .await;
    }
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    // Wait until the workflow has started and records its roles. Runs whose defaults pick
    // non-agy stages may pause on a question, so only agy selections wait for the run to end.
    let trace_path = root.join("sessions").join(&conv).join("trace.jsonl");
    let mut wf_start = Value::Null;
    for _ in 0..400 {
        if let Ok(text) = std::fs::read_to_string(&trace_path) {
            if let Some(ev) = text
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|e| e["type"] == "workflow.start")
            {
                wf_start = ev;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let run = if selected.is_some() && !explicit_roles {
        wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await
    } else {
        Value::Null
    };
    if !run.is_null() {
        validate_and_read_trace(&root, &conv);
    }
    let argv = std::fs::read_to_string(&argv_log).unwrap_or_default();
    let local_calls: Vec<Value> = local.script.requests();
    let sub_runs: Vec<Value> = exeat.sub_run_requests.lock().unwrap().clone();
    daemon.stop().await;
    drop(_agy_guard);
    (
        wf_start,
        argv,
        vec![
            run,
            json!({"local_calls": local_calls.len()}),
            json!({"subscription_runs": sub_runs.len()}),
        ],
    )
}

#[tokio::test]
async fn conversation_agy_model_runs_coding_workflow_on_agy_issue_85() {
    for selected in ["agent/agy/gemini-4-neon-medium", "agent/agy"] {
        let (wf_start, argv, summary) =
            conversation_selected_agy_drives_coding_roles_issue_85(Some(selected), false).await;
        let roles = &wf_start["roles"];
        assert_eq!(
            roles["planner"], "agent/agy/gemini-4-neon-high",
            "{selected}: {wf_start} {summary:?}"
        );
        assert_eq!(
            roles["coder"], "agent/agy/gemini-4-hydrogen-high",
            "{selected}: {wf_start}"
        );
        assert_eq!(
            roles["reviewer"], "agent/agy/gemini-4-neon-high",
            "{selected}: {wf_start}"
        );
        assert_eq!(
            roles["rereviewer"], "agent/agy/gemini-4-neon-high",
            "{selected}: {wf_start}"
        );
        assert_eq!(
            summary[0]["state"], "success",
            "{selected}: {summary:?}\n{argv}"
        );
        assert_eq!(
            summary[1]["local_calls"], 0,
            "{selected}: planner/reviewer left agy"
        );
        assert_eq!(
            summary[2]["subscription_runs"], 3,
            "{selected}: plan + code + review must run as containerized agy through exeat"
        );
        let lines: Vec<&str> = argv.lines().filter(|l| l.starts_with("ARGS:")).collect();
        assert_eq!(
            lines.len(),
            3,
            "{selected}: expected plan + code + review agy calls: {argv}"
        );
        assert!(
            lines[0].contains("[--model=gemini-4-neon-high]")
                && lines[0].contains("[--disable-slash-commands]")
                && lines[0].contains("write_file(*)")
                && !lines[0].contains("--mode="),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("[--model=gemini-4-hydrogen-high]")
                && lines[1].contains("[--mode=accept-edits]"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("[--model=gemini-4-neon-high]")
                && lines[2].contains("[--disable-slash-commands]")
                && lines[2].contains("write_file(*)")
                && !lines[2].contains("--mode="),
            "{}",
            lines[2]
        );
        assert!(
            !argv.contains("neon-medium"),
            "selected chat model must not be used for stages: {argv}"
        );
    }
}

#[tokio::test]
async fn conversation_without_agy_keeps_default_coding_roles_issue_85() {
    let (wf_start, _argv, _summary) =
        conversation_selected_agy_drives_coding_roles_issue_85(None, false).await;
    let roles = &wf_start["roles"];
    assert_eq!(roles["planner"], "frontier/haiku", "{wf_start}");
    assert_eq!(roles["coder"], "agent/claude", "{wf_start}");
}

#[tokio::test]
async fn conversation_agy_keeps_explicit_planner_role_issue_85() {
    let (wf_start, _argv, _summary) =
        conversation_selected_agy_drives_coding_roles_issue_85(Some("agent/agy"), true).await;
    let roles = &wf_start["roles"];
    assert_eq!(roles["planner"], "frontier/haiku", "{wf_start}");
    assert_eq!(
        roles["coder"], "agent/agy/gemini-4-hydrogen-high",
        "{wf_start}"
    );
    assert_eq!(
        roles["reviewer"], "agent/agy/gemini-4-neon-high",
        "{wf_start}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coding_workflow_auto_emits_preview_for_generated_html() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    let outside = tempfile::tempdir().unwrap();
    let secret_html = outside.path().join("secret.html");
    std::fs::write(&secret_html, "<title>Secret</title>").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    let mock_agy = tmp.path().join("mock-agy");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "--mode=accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done
if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
  cat > bill-splitter.html <<'HTML'
<!doctype html>
<html><head><title>Bill Splitter</title></head><body><h1>Split</h1></body></html>
HTML
  ln -sf "{secret}" evil.html
  printf 'Created bill-splitter.html.\n'
else
  printf '## Plan\n1. Create bill-splitter.html.\n\n## Deliverables\n- bill-splitter.html\n\n## Verify\n- grep -q "Bill Splitter" bill-splitter.html\n\n## Required tests\n- bill-splitter.html\n'
fi
"#,
        secret = secret_html.display(),
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(
        &mock_agy,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);

    let model = start_local_model().await;
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"Clean single-file HTML page.","blockers":[]}"#,
    ));

    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat_with_agents(tmp.path(), vec![], vec![]).await;

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "mock-reviewer" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
  tools:
    project: "{}"
    command: "{}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: [agent/agy/gemini-4-neon-high]
      coder: [agent/agy/gemini-4-hydrogen-high]
      reviewer: [local/m]
    verify:
      commands: ["grep -q 'Bill Splitter' bill-splitter.html"]
      planner_commands: never
"#,
        model.base_url,
        proj.display(),
        proj.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let c2 = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "Build a bill splitter HTML page", "workflow": "code"})),
        )
        .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    let c3 = daemon.client();
    let conv3 = conv.clone();
    let history = blocking(move || {
        c3.call("GET", &format!("/v1/conversations/{conv3}/messages"), None)
            .unwrap()
    })
    .await;
    let previews = history["previews"].as_array().expect("previews array");
    assert_eq!(previews.len(), 1, "previews: {previews:?}");
    assert_eq!(previews[0]["path"], "bill-splitter.html");
    assert_eq!(previews[0]["title"], "Bill Splitter");
    assert_eq!(previews[0]["kind"], "page");

    let trace_raw = std::fs::read_to_string(Paths::under(root.clone()).trace(&conv)).unwrap();
    let violations = planloop_contract::validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "trace violations: {violations:?}");

    daemon.stop().await;
}

// ---------- #104: edit intent in a conversation's own folder ----------

/// The coding script for one planned, written, approved change of `index.html`.
fn push_index_html_change(model: &LocalModelServer, html: &str) {
    model.script.push(MockReply::text(
        "## Goal\nUpdate the bill splitter page.\n\n## Deliverables\n- `index.html`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write index.html\n",
    ));
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": html}),
    ));
    model.script.push(MockReply::text("Updated index.html."));
    model.script.push(MockReply::text(
        r#"{"verdict":"approve","summary":"index.html updated.","blockers":[]}"#,
    ));
}

async fn post_in(daemon: &Daemon, conv: &str, content: &str) -> Value {
    let c = daemon.client();
    let (conv, content) = (conv.to_string(), content.to_string());
    blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&json!({ "content": content })),
        )
        .unwrap()
    })
    .await
}

/// The pending `workflow.code` approval for `run`, waited for.
async fn edit_approval(daemon: &Daemon, run: &str) -> Value {
    let c = daemon.client();
    let run = run.to_string();
    blocking(move || {
        for _ in 0..400 {
            let v = c.call("GET", "/v1/approvals", None).unwrap();
            if let Some(a) = v["approvals"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["run"] == run.as_str() && a["tool"] == "workflow.code")
            {
                return a.clone();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("no workflow.code approval for {run}");
    })
    .await
}

fn workflow_started(root: &Path, conv: &str, run: &str) -> bool {
    validate_and_read_trace(root, conv)
        .iter()
        .any(|e| e["type"] == "workflow.start" && e["run"] == run)
}

#[tokio::test]
async fn edit_intent_follow_ups_code_greetings_chat_and_unclear_edits_ask_first() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&shared);
    // A leftover from some other piece of work, in the shared folder.
    std::fs::write(shared.join("leftover.html"), "<title>Old</title>").unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;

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
    # These tests are about follow-ups to a coding run; a one-file page request would
    # otherwise take the single-turn artifact fast path (tests/artifact_fast_path.rs).
    single_turn_artifacts: false
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        shared.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);
    let daemon = Daemon::start(&root).await;

    // --- A: a greeting stays chat, a build request codes, and its follow-up codes too. ---
    let c = daemon.client();
    let a = blocking(move || c.create_conversation().unwrap()).await;
    let a_dir = root.join("workspaces").join(&a);
    assert!(a_dir.is_dir());
    assert_eq!(
        std::fs::read_dir(&a_dir).unwrap().count(),
        0,
        "empty, no .git"
    );

    model.script.push(MockReply::text("Hi! All good here."));
    let posted = post_in(&daemon, &a, "hi, how's it?").await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    let trace = validate_and_read_trace(&root, &a);
    assert!(!trace.iter().any(|e| e["type"] == "workflow.start"));
    assert!(
        !trace
            .iter()
            .any(|e| e["type"] == "tool.call" && e["tool"] == "exeat.write"),
        "a greeting writes nothing"
    );
    // Still empty: a chat turn never makes the git repository.
    assert!(!a_dir.join(".git").exists());
    // The greeting's model request saw no leftover from the shared folder.
    assert!(!model.script.requests()[0].to_string().contains("leftover"));

    push_index_html_change(&model, "<title>Split the Bill</title>\n");
    let posted = post_in(&daemon, &a, "Build a bill splitter web page in index.html").await;
    assert_eq!(posted["workflow"], "coding", "{posted}");
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    // Made a git repository right before the workflow ran, in A's own folder.
    assert!(a_dir.join(".git").is_dir());
    assert!(a_dir.join("index.html").is_file());
    assert!(
        !shared.join("index.html").exists(),
        "the shared folder is untouched"
    );

    push_index_html_change(
        &model,
        "<title>Split the Bill</title>\n<p>Tax and tip</p>\n",
    );
    let posted = post_in(&daemon, &a, "It should include tax and tip").await;
    assert_eq!(
        posted["workflow"], "coding",
        "a refinement after a coding run continues it: {posted}"
    );
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(workflow_started(&root, &a, &run_id));
    assert!(std::fs::read_to_string(a_dir.join("index.html"))
        .unwrap()
        .contains("Tax and tip"));

    // --- B: no coding run yet, but there is a page: an unclear edit asks first. ---
    let c = daemon.client();
    let b = blocking(move || c.create_conversation().unwrap()).await;
    let b_dir = root.join("workspaces").join(&b);
    std::fs::write(b_dir.join("index.html"), "<title>Mine</title>").unwrap();
    // B sees none of A's files.
    assert!(!b_dir.join(".git").exists());

    // Denied: answered in chat, read-only, no workflow.
    model
        .script
        .push(MockReply::text("I'd change the background colour to blue."));
    let posted = post_in(&daemon, &b, "make it blue").await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let approval = edit_approval(&daemon, &run_id).await;
    assert_eq!(approval["state"], "pending");
    assert_eq!(approval["conv"], b.as_str());
    let id = approval["id"].as_str().unwrap().to_string();
    let c = daemon.client();
    blocking(move || {
        c.call("POST", &format!("/v1/approvals/{id}/deny"), None)
            .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    assert!(!workflow_started(&root, &b, &run_id));
    assert!(
        !b_dir.join(".git").exists(),
        "denied: nothing set up for coding"
    );
    assert_eq!(
        std::fs::read_to_string(b_dir.join("index.html")).unwrap(),
        "<title>Mine</title>"
    );

    // Approved: the same run becomes a coding run in B's folder.
    push_index_html_change(
        &model,
        "<title>Mine</title>\n<style>body{background:green}</style>\n",
    );
    let posted = post_in(&daemon, &b, "make it green").await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let approval = edit_approval(&daemon, &run_id).await;
    let id = approval["id"].as_str().unwrap().to_string();
    let c = daemon.client();
    blocking(move || {
        c.call("POST", &format!("/v1/approvals/{id}/approve"), None)
            .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(run["workflow"]["kind"], "coding", "{run}");
    assert!(workflow_started(&root, &b, &run_id));
    assert!(b_dir.join(".git").is_dir());
    assert!(std::fs::read_to_string(b_dir.join("index.html"))
        .unwrap()
        .contains("green"));
    // A's page is A's alone.
    assert!(!std::fs::read_to_string(a_dir.join("index.html"))
        .unwrap()
        .contains("green"));
    // The trace of the approved run holds the approval, then the workflow, and replays cleanly.
    let trace = validate_and_read_trace(&root, &b);
    let asked = trace
        .iter()
        .position(|e| e["type"] == "approval.requested" && e["run"] == run_id.as_str())
        .unwrap();
    let started = trace
        .iter()
        .position(|e| e["type"] == "workflow.start" && e["run"] == run_id.as_str())
        .unwrap();
    assert!(asked < started);

    daemon.stop().await;
}

/// Bosun's review of #108: ordinary follow-ups after a coding run stay in chat, compliments
/// don't ask, greeting-prefixed edits still reach coding, questions naming a file don't ask,
/// and coding done before a workspace switch doesn't carry over to the new folder.
#[tokio::test]
async fn bosun_review_follow_ups_greetings_questions_and_workspace_switches() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&shared);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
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
    # These tests are about follow-ups to a coding run; a one-file page request would
    # otherwise take the single-turn artifact fast path (tests/artifact_fast_path.rs).
    single_turn_artifacts: false
    cross_family: off
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        model.base_url,
        shared.display(),
        mcp.display(),
    );
    write_cfg(&root, &yaml);
    let daemon = Daemon::start(&root).await;

    let pending_edit_approval = |run: String| {
        let c = daemon.client();
        blocking(move || {
            let v = c.call("GET", "/v1/approvals", None).unwrap();
            v["approvals"].as_array().unwrap().iter().any(|a| {
                a["run"] == run.as_str() && a["tool"] == "workflow.code" && a["state"] == "pending"
            })
        })
    };
    // Sends the message and checks it stayed in chat with no coding workflow and no edit
    // approval.
    macro_rules! stays_chat {
        ($conv:expr, $content:expr) => {{
            let conv: String = $conv;
            let content: &str = $content;
            model.script.push(MockReply::text("Sure, here you go."));
            let posted = post_in(&daemon, &conv, content).await;
            assert!(posted["workflow"].is_null(), "{content}: {posted}");
            let run_id = posted["run"].as_str().unwrap().to_string();
            let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
            assert_eq!(run["state"], "success", "{content}: {run}");
            assert!(run["workflow"].is_null(), "{content}: {run}");
            assert!(!workflow_started(&root, &conv, &run_id), "{content}");
            assert!(!pending_edit_approval(run_id).await, "{content} asked");
        }};
    }

    // --- A: build a page, then ordinary follow-ups and compliments stay chat. ---
    let c = daemon.client();
    let a = blocking(move || c.create_conversation().unwrap()).await;
    let a_dir = root.join("workspaces").join(&a);
    push_index_html_change(&model, "<title>Split the Bill</title>\n");
    let posted = post_in(&daemon, &a, "Build a bill splitter web page in index.html").await;
    assert_eq!(posted["workflow"], "coding", "{posted}");
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");

    for m in [
        "let me think",
        "show me the error",
        "can you list the files?",
        "could you give me a summary?",
        "ok, keep that in mind",
        "list the files",
        "try again",
        "use the second option",
        "That would be great, thanks!",
        "It would be nice to know",
    ] {
        stays_chat!(a.clone(), m);
    }

    // Greeting-prefixed follow-up edits still continue coding.
    for (m, marker) in [
        ("Hi, it should include tax and tip", "Tax and tip"),
        ("Hey, add a reset button", "Reset"),
    ] {
        push_index_html_change(
            &model,
            &format!("<title>Split the Bill</title>\n<p>{marker}</p>\n"),
        );
        let posted = post_in(&daemon, &a, m).await;
        assert_eq!(posted["workflow"], "coding", "{m}: {posted}");
        let run_id = posted["run"].as_str().unwrap().to_string();
        let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
        assert_eq!(run["state"], "success", "{m}: {run}");
        assert!(workflow_started(&root, &a, &run_id), "{m}");
        assert!(
            std::fs::read_to_string(a_dir.join("index.html"))
                .unwrap()
                .contains(marker),
            "{m}"
        );
    }

    // --- B: no coding run yet; a question naming a file doesn't ask to edit. ---
    let c = daemon.client();
    let b = blocking(move || c.create_conversation().unwrap()).await;
    let b_dir = root.join("workspaces").join(&b);
    std::fs::write(b_dir.join("index.html"), "<title>Mine</title>").unwrap();
    stays_chat!(b.clone(), "What does index.html do?");
    stays_chat!(b.clone(), "That would be great, thanks!");

    // A greeting-prefixed unclear edit with a page there asks first (denied: chat).
    model
        .script
        .push(MockReply::text("I'd change the background colour to blue."));
    let posted = post_in(&daemon, &b, "Hi, make it blue").await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let approval = edit_approval(&daemon, &run_id).await;
    assert_eq!(approval["state"], "pending");
    let id = approval["id"].as_str().unwrap().to_string();
    let c = daemon.client();
    blocking(move || {
        c.call("POST", &format!("/v1/approvals/{id}/deny"), None)
            .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(!workflow_started(&root, &b, &run_id));

    // --- C: coding in the isolated folder, then attach a project: no carry-over. ---
    std::fs::write(shared.join("index.html"), "<title>Project</title>").unwrap();
    let c = daemon.client();
    let shared_s = shared.display().to_string();
    let a_put = a.clone();
    blocking(move || {
        c.call(
            "PUT",
            &format!("/v1/conversations/{a_put}/workspace"),
            Some(&json!({"project": shared_s})),
        )
        .unwrap()
    })
    .await;
    let trace = validate_and_read_trace(&root, &a);
    // The latest coding run's folder is kept, and it is the isolated one, not the project.
    let meta: Value = serde_json::from_slice(
        &std::fs::read(root.join("sessions").join(&a).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert!(
        meta["coding_folder"]
            .as_str()
            .unwrap()
            .ends_with(&format!("workspaces/{a}")),
        "{meta}"
    );
    assert!(trace.iter().any(|e| e["type"] == "workflow.start"));
    // The refinement now asks first instead of coding in the project unasked.
    model
        .script
        .push(MockReply::text("I'd add tax and tip to the total."));
    let posted = post_in(&daemon, &a, "It should include tax and tip").await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let approval = edit_approval(&daemon, &run_id).await;
    assert_eq!(approval["state"], "pending");
    let id = approval["id"].as_str().unwrap().to_string();
    let c = daemon.client();
    blocking(move || {
        c.call("POST", &format!("/v1/approvals/{id}/deny"), None)
            .unwrap()
    })
    .await;
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(!workflow_started(&root, &a, &run_id));
    assert_eq!(
        std::fs::read_to_string(shared.join("index.html")).unwrap(),
        "<title>Project</title>"
    );

    daemon.stop().await;
}
