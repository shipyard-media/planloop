//! End-to-end tests for the single-turn artifact fast path (`planloopd::artifact`): a clearly
//! standalone one-off file request runs as ONE ordinary turn in the conversation's workspace
//! (HTTP model or subscription agent), never the four-stage coding workflow, unless the caller
//! asks for `workflow: code` or config turns the fast path off. Every trace written is
//! validated against both `validate_trace_event` and `validate_trace_replay`.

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
use planloop_contract::{validate_trace_event, validate_trace_replay};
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
}

impl MockReply {
    fn text(s: impl Into<String>) -> Self {
        Self::Text {
            content: s.into(),
            cost_usd: None,
            delay_ms: 0,
        }
    }
    fn tool(name: &str, args: Value) -> Self {
        Self::ToolCalls {
            calls: vec![(name.to_string(), args)],
            cost_usd: None,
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
    sub_write: Arc<Mutex<Option<(String, String)>>>,
    /// Offers Kip's own tools to the agents it runs.
    bridge: Arc<std::sync::atomic::AtomicBool>,
    sessions: Arc<Mutex<Vec<MockSubSession>>>,
    events: tokio::sync::broadcast::Sender<Value>,
}

async fn exeat_health(State(st): State<MockExeat>) -> Response {
    let mut capabilities = vec!["egress.v1", "approvals"];
    if st.bridge.load(std::sync::atomic::Ordering::SeqCst) {
        capabilities.push("mcp_bridge");
    }
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "capabilities": capabilities,
        "egress": {"providers": st.providers}
    }))
    .into_response()
}

async fn exeat_setup(State(st): State<MockExeat>) -> Response {
    let agents: Vec<Value> = st
        .agents
        .iter()
        .map(|a| json!({"name": a, "available": true, "auth": "subscription", "subscription_signed_in": true}))
        .collect();
    axum::Json(json!({"ready": true, "agents": agents})).into_response()
}

async fn exeat_addons() -> Response {
    axum::Json(json!({"agents": [], "addons": []})).into_response()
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

async fn exeat_start_run(
    State(st): State<MockExeat>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    st.sub_run_requests.lock().unwrap().push(body.clone());
    let agent = body["agent"].as_str().unwrap_or("claude").to_string();
    let n = st.sub_run_requests.lock().unwrap().len();
    let sbx = format!("sbx_wf{n:04}");
    let reply = st.sub_run_reply.lock().unwrap().clone();
    let exit = 0i32;
    // A subscription agent that writes: the file lands in the session's project folder
    // (`/work` inside the container), as the real CLI's Write tool would put it.
    if let (Some((rel, content)), Some(project)) = (
        st.sub_write.lock().unwrap().clone(),
        body["project"].as_str(),
    ) {
        std::fs::write(Path::new(project).join(rel), content).unwrap();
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
}

impl Drop for MockExeatGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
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
        bridge: Default::default(),
        providers: providers.into_iter().map(str::to_string).collect(),
        agents: agents.into_iter().map(str::to_string).collect(),
        models: ScriptedModel::default(),
        egress_requests: Default::default(),
        sub_run_requests: Default::default(),
        sub_run_reply: Arc::new(Mutex::new(String::new())),
        sub_write: Default::default(),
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
    (
        MockExeatGuard {
            _stop: tx,
            socket: sock,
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

// ---------- single-turn artifact helpers ----------

const PAGE: &str = "<!doctype html><html><head><title>Check Splitter</title><style>body{font:16px sans-serif}</style></head><body><h1>Split the check</h1><script>function split(t,n){return (t/n).toFixed(2)}</script></body></html>\n";

const RECEIPT_REQUEST: &str =
    "Make me a quick html file to split this check between the 3 of us, 20% tip";

/// A config whose coding workflow is on (`auto`) and runs on `local/m`. `extra` adds lines
/// under `workflows.coding` (for example `single_turn_artifacts: false`).
fn artifact_yaml(model_url: &str, proj: &Path, mcp: &Path, extra: &str) -> String {
    format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{model_url}", model: "qwen2.5-coder:7b", vision: true }}
  fallback: [local/m]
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
    roles:
      planner: [local/m]
      coder: [local/m]
      reviewer: [local/m]
      rereviewer: [local/m]
    verify:
      commands: ["true"]
      planner_commands: never
{extra}"#,
        proj.display(),
        mcp.display(),
    )
}

async fn post_message(daemon: &Daemon, conv: &str, body: Value) -> Value {
    let c = daemon.client();
    let conv = conv.to_string();
    blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&body),
        )
        .unwrap()
    })
    .await
}

/// Uploads a tiny JPEG (a "receipt photo") to the conversation and returns its attachment id.
async fn upload_receipt(sock: PathBuf, conv: String) -> String {
    blocking(move || {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let jpeg: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00receipt\xff\xd9";
        let mut s = UnixStream::connect(&sock).unwrap();
        let req = format!(
            "POST /v1/conversations/{conv}/attachments?name=Photo.jpeg HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            jpeg.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(jpeg).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body: Value = serde_json::from_slice(&raw[split + 4..]).unwrap();
        body["id"]
            .as_str()
            .unwrap_or_else(|| panic!("upload failed: {body}"))
            .to_string()
    })
    .await
}

fn of_run<'a>(evs: &'a [Value], run: &str, ty: &str) -> Vec<&'a Value> {
    evs.iter()
        .filter(|e| e["run"] == run && e["type"] == ty)
        .collect()
}

/// No coding-workflow events at all: no `workflow.start`, no stages (plan, verify, …), no
/// `workflow.verify`, and no approval asked for verify commands.
fn assert_no_workflow(evs: &[Value], run: &str) {
    for e in evs.iter().filter(|e| e["run"] == run) {
        let ty = e["type"].as_str().unwrap_or("");
        assert!(!ty.starts_with("workflow."), "unexpected {ty}: {e}");
        assert!(e.get("stage").is_none(), "unexpected stage: {e}");
        if ty == "approval.requested" {
            panic!("a single-artifact turn asked for approval: {e}");
        }
    }
}

fn user_text(msg: &Value) -> String {
    match &msg["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Waits for the run's `workflow.start` (proof the coding workflow took the message), then
/// cancels the run and waits for it to end: these tests are about routing, not the workflow.
async fn expect_coding_workflow(daemon: &Daemon, conv: &str, run_id: &str) -> Vec<Value> {
    let trace = daemon.root.join("sessions").join(conv).join("trace.jsonl");
    let run = run_id.to_string();
    let started = blocking(move || {
        for _ in 0..400 {
            let text = std::fs::read_to_string(&trace).unwrap_or_default();
            if text.lines().any(|l| {
                serde_json::from_str::<Value>(l)
                    .is_ok_and(|e| e["run"] == run.as_str() && e["type"] == "workflow.start")
            }) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    })
    .await;
    assert!(started, "the coding workflow never started for {run_id}");
    let c = daemon.client();
    let id = run_id.to_string();
    blocking(move || c.call("POST", &format!("/v1/runs/{id}/cancel"), None))
        .await
        .ok();
    let _ = wait_for_run_end(daemon.client(), run_id.to_string()).await;
    validate_and_read_trace(&daemon.root, conv)
}

// ---------- tests ----------

/// Bug bash review, Dec 22: everyday asks in a new chat are answered in the chat. The model
/// is never told to save a file, no workflow runs and nothing is written; a reminder is set
/// with the reminder tool, not saved as a file.
#[tokio::test]
async fn everyday_asks_are_answered_in_the_chat_without_a_file() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));
    let daemon = Daemon::start(&root).await;
    let asks = [
        "Make me a grocery list for tacos",
        "Make a list of three dinner ideas",
        "Fix the grammar in this sentence: me and him goes to the store",
        "Our team met on Tuesday to talk about the plan for the next quarter, and we decided to meet again next week.\n\nCan you make this shorter?",
    ];
    for ask in asks {
        model
            .script
            .push(MockReply::text("Here you go: an answer in the chat."));
        let before = model.script.requests().len();
        let c = daemon.client();
        let conv = blocking(move || c.create_conversation().unwrap()).await;
        let posted = post_message(&daemon, &conv, json!({"content": ask, "client": "kip"})).await;
        let run_id = posted["run"].as_str().unwrap().to_string();
        let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
        assert_eq!(run["state"], "success", "{ask}: {run}");
        assert!(run["workflow"].is_null(), "{ask}: {run}");
        let reqs = model.script.requests();
        assert_eq!(reqs.len(), before + 1, "{ask}: one model turn");
        let last_user = reqs[before]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap()
            .clone();
        assert!(
            !user_text(&last_user).contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION),
            "{ask}: told to save a file"
        );
        let evs = validate_and_read_trace(&root, &conv);
        assert_no_workflow(&evs, &run_id);
        assert!(of_run(&evs, &run_id, "preview").is_empty(), "{ask}");
        let ws = root.join("workspaces").join(&conv);
        let made: Vec<String> = std::fs::read_dir(&ws)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| !n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        assert!(made.is_empty(), "{ask}: made {made:?}");
    }

    // The reminder is set with the reminder tool, in this test copy only.
    model.script.push(MockReply::tool(
        "schedule__add",
        json!({"kind": "reminder", "text": "Check the oven", "in_minutes": 20}),
    ));
    model
        .script
        .push(MockReply::text("I'll remind you in 20 minutes."));
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Create a reminder to check the oven in 20 minutes", "client": "kip", "time_zone": "America/Los_Angeles"}),
    )
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    let c = daemon.client();
    let items = blocking(move || c.call("GET", "/v1/schedule", None).unwrap()).await;
    let list = items["items"].as_array().unwrap();
    assert!(
        list.iter().any(|i| i["text"] == "Check the oven"),
        "{items}"
    );
    let ws = root.join("workspaces").join(&conv);
    let made: Vec<String> = std::fs::read_dir(&ws)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    assert!(made.is_empty(), "reminder made {made:?}");
    daemon.stop().await;
}

/// Receipt test, Dec 22: the dictated request that went into the four-stage workflow is one
/// turn that writes the page, with the photo, and no plan, tests or review.
#[tokio::test]
async fn the_dictated_receipt_request_is_one_turn_with_a_page() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::tool(
        "files__write",
        json!({"path": "index.html", "content": PAGE}),
    ));
    model.script.push(MockReply::text("I made `index.html`."));
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));
    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let att = upload_receipt(daemon.socket.clone(), conv.clone()).await;
    // From Kip, as it was sent: Kip's turns write with files__write.
    let dictated = "Make me a quick age to mail page that lets me split this check up and pick the items that I am responsible to pay for if you see multiple quantity breakdown out in individual lines so I can check them individually and make it so each one has a slider from 0 to 100% so I can decide to pay for maybe half of an appetizer or whatever";
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": dictated, "attachments": [att], "client": "kip"}),
    )
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(model.script.requests().len(), 2, "one turn");
    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    let types: Vec<String> = evs
        .iter()
        .map(|e| format!("{}:{}", e["type"], e["path"]))
        .collect();
    assert_eq!(of_run(&evs, &run_id, "preview").len(), 1, "{types:?}");
    let ws = root.join("workspaces").join(&conv);
    assert!(ws.join("index.html").exists());
    assert!(
        !ws.join("tests").exists(),
        "no test files for a one-off page"
    );
    daemon.stop().await;
}

/// planloop#149: after Kip made a page in this conversation's own folder, "Change the letters
/// to green." is one ordinary turn too: no coding workflow and no question first.
#[tokio::test]
async fn a_small_change_to_the_page_made_here_is_one_turn_without_asking() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": PAGE}),
    ));
    model
        .script
        .push(MockReply::text("I made `index.html`, a check splitter."));
    let green = PAGE.replace("font:16px sans-serif", "font:16px sans-serif;color:green");
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": green}),
    ));
    model.script.push(MockReply::text(
        "The letters in `index.html` are green now.",
    ));
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let first = post_message(&daemon, &conv, json!({"content": RECEIPT_REQUEST})).await;
    let first_run = first["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), first_run).await;
    assert_eq!(run["state"], "success", "{run}");

    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Change the letters to green."}),
    )
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    assert_eq!(model.script.requests().len(), 4, "two turns, nothing more");
    let ws = root.join("workspaces").join(&conv);
    assert_eq!(
        std::fs::read_to_string(ws.join("index.html")).unwrap(),
        green
    );
    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    assert_eq!(
        of_run(&evs, &run_id, "preview").len(),
        1,
        "the page is checked again"
    );
    daemon.stop().await;
}

/// An HTTP model answers a receipt photo + "make me a quick html file" in ONE ordinary
/// tool-enabled turn: the page is written in the conversation's own workspace, `file.change`
/// (`root: "project"`) and `preview` are traced, and no coding-workflow event appears.
#[tokio::test]
async fn http_model_single_artifact_runs_one_turn_with_file_change_and_preview() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    model.script.push(MockReply::tool(
        "exeat__write",
        json!({"path": "index.html", "content": PAGE}),
    ));
    model.script.push(MockReply::text(
        "I created `index.html`, a check splitter with a 20% tip for 3 people.",
    ));
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    // A new conversation gets an isolated folder of its own (#104).
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let att = upload_receipt(daemon.socket.clone(), conv.clone()).await;

    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": RECEIPT_REQUEST, "attachments": [att]}),
    )
    .await;
    assert!(
        posted["workflow"].is_null(),
        "the receipt must not announce a coding run: {posted}"
    );
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    assert_eq!(run["alias"], "local/m");

    // One turn: the write tool call and the final reply, no planner/reviewer calls.
    let reqs = model.script.requests();
    assert_eq!(reqs.len(), 2, "expected one tool-enabled turn: {reqs:#?}");
    let first = &reqs[0];
    assert!(
        first["tools"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["function"]["name"] == "exeat__write")),
        "the turn must be able to write: {first}"
    );
    let msgs = first["messages"].as_array().unwrap();
    let last_user = msgs.iter().rev().find(|m| m["role"] == "user").unwrap();
    let text = user_text(last_user);
    assert!(text.contains(RECEIPT_REQUEST), "{text}");
    assert!(
        text.contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION),
        "the focused single-artifact instruction must reach the model: {text}"
    );
    // The receipt photo reaches the model as an image, as in any chat turn.
    assert!(
        last_user["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url")),
        "the receipt image must be sent to the model: {last_user}"
    );
    assert!(exeat.sub_run_requests.lock().unwrap().is_empty());

    // The page is in the conversation's own folder.
    let ws = root.join("workspaces").join(&conv);
    assert_eq!(
        std::fs::read_to_string(ws.join("index.html")).unwrap(),
        PAGE
    );
    assert!(!proj.join("index.html").exists());

    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    let changes = of_run(&evs, &run_id, "file.change");
    let page_changes: Vec<_> = changes
        .iter()
        .filter(|e| e["root"] == "project" && e["path"] == "index.html")
        .collect();
    assert_eq!(
        page_changes.len(),
        1,
        "one file.change per file: {changes:#?}"
    );
    let previews = of_run(&evs, &run_id, "preview");
    assert_eq!(previews.len(), 1, "{previews:#?}");
    assert_eq!(previews[0]["path"], "index.html");
    assert_eq!(previews[0]["title"], "Check Splitter");
    assert_eq!(previews[0]["kind"], "page");
    let ends = of_run(&evs, &run_id, "run.end");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["status"], "success");
    let replies: Vec<_> = of_run(&evs, &run_id, "message")
        .into_iter()
        .filter(|e| e["role"] == "assistant")
        .collect();
    assert_eq!(replies.len(), 1);
    assert!(replies[0]["content"]
        .as_str()
        .unwrap()
        .contains("index.html"));
    // The trace keeps the person's own words, not the instruction.
    let asked = of_run(&evs, &run_id, "message")
        .into_iter()
        .find(|e| e["role"] == "user")
        .unwrap();
    assert_eq!(asked["content"], RECEIPT_REQUEST);

    daemon.stop().await;
}

/// `agent/claude` takes the same single turn in `ArtifactWrite` mode (with
/// `--permission-mode acceptEdits`, file tools only, no shell), in a shared project that happens to hold a stray
/// `package.json`; the file it writes gets `file.change` and `preview`.
#[tokio::test]
async fn subscription_agent_single_artifact_writes_with_accept_edits() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    // A stray package.json in the shared folder does not change what was asked for.
    std::fs::write(proj.join("package.json"), "{\"name\": \"stray\"}\n").unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    *exeat.sub_write.lock().unwrap() = Some(("calculator.html".into(), PAGE.into()));
    *exeat.sub_run_reply.lock().unwrap() =
        "Created `calculator.html`: a single-page HTML calculator with inline CSS and JS.".into();
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&daemon.root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Build a single-page HTML calculator", "alias": "agent/claude"}),
    )
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");

    // Exactly one agent session, allowed to write.
    let reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "{reqs:#?}");
    assert_eq!(reqs[0]["agent"], "claude");
    assert_eq!(
        reqs[0]["command"],
        json!([
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--no-session-persistence",
            "--permission-mode",
            "acceptEdits",
            "--allowedTools",
            "Edit,Write,Read,Glob,Grep",
            "--disallowedTools",
            "Bash,NotebookEdit",
            "--allowedTools",
            "WebSearch"
        ]),
        "a single-artifact turn runs claude in ArtifactWrite mode (no shell): {}",
        reqs[0]
    );
    let prompt = reqs[0]["prompt"].as_str().unwrap();
    assert!(
        prompt.contains("Build a single-page HTML calculator"),
        "{prompt}"
    );
    assert!(
        prompt.contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION),
        "{prompt}"
    );
    assert!(
        !prompt.contains("This turn is read-only"),
        "a writing turn must not be told it is read-only: {prompt}"
    );
    // No HTTP model was used at all, planner or otherwise.
    assert!(model.script.requests().is_empty());
    assert!(exeat.egress_requests.lock().unwrap().is_empty());

    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    let changes = of_run(&evs, &run_id, "file.change");
    assert!(
        changes
            .iter()
            .any(|e| e["root"] == "project" && e["path"] == "calculator.html"),
        "{changes:#?}"
    );
    assert!(
        !changes.iter().any(|e| e["path"] == "package.json"),
        "untouched files are not this turn's work: {changes:#?}"
    );
    let previews = of_run(&evs, &run_id, "preview");
    assert_eq!(previews.len(), 1, "{previews:#?}");
    assert_eq!(previews[0]["path"], "calculator.html");

    daemon.stop().await;
}

/// A subscription agent that says it may not write fails the turn with a clear error; it
/// never falls back to the configured HTTP fallback model or a paid egress model.
#[tokio::test]
async fn subscription_agent_write_refusal_errors_without_fallback() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    *exeat.sub_run_reply.lock().unwrap() =
        "I can't create the file: write permission hasn't been granted for /work.".into();
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Write a standalone SVG diagram of the water cycle", "alias": "agent/claude"}),
    )
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "error", "{run}");
    let err = run["error"].as_str().unwrap_or("");
    assert!(err.contains("agent/claude"), "{err}");
    assert!(err.contains("write permission"), "{err}");
    assert!(err.contains("did not switch to another model"), "{err}");

    assert_eq!(exeat.sub_run_requests.lock().unwrap().len(), 1);
    assert!(
        model.script.requests().is_empty(),
        "must not fall back to the HTTP model"
    );
    assert!(
        exeat.egress_requests.lock().unwrap().is_empty(),
        "must not fall back to a paid egress model"
    );

    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    assert!(of_run(&evs, &run_id, "preview").is_empty());
    let end = of_run(&evs, &run_id, "run.end");
    assert_eq!(end[0]["status"], "error");

    daemon.stop().await;
}

/// `workflows.coding.single_turn_artifacts: false` sends the same request back to the coding
/// workflow.
#[tokio::test]
async fn single_turn_artifacts_off_routes_back_to_the_coding_workflow() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(
        &root,
        &artifact_yaml(
            &model.base_url,
            &proj,
            &mcp,
            "    single_turn_artifacts: false\n",
        ),
    );

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Build a single-page HTML calculator"}),
    )
    .await;
    assert_eq!(posted["workflow"], "coding", "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let evs = expect_coding_workflow(&daemon, &conv, &run_id).await;
    assert_eq!(of_run(&evs, &run_id, "workflow.start").len(), 1);

    daemon.stop().await;
}

/// An explicit `workflow: code` always runs the full coding workflow, even for a request the
/// fast path would take; `workflow: chat` stays a read-only chat turn.
#[tokio::test]
async fn explicit_workflow_overrides_bypass_the_fast_path() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;

    // `code`: the full workflow, starting with its plan stage.
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Build a single-page HTML calculator", "workflow": "code"}),
    )
    .await;
    assert_eq!(posted["workflow"], "coding", "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let evs = expect_coding_workflow(&daemon, &conv, &run_id).await;
    assert_eq!(of_run(&evs, &run_id, "workflow.start").len(), 1);
    assert!(
        of_run(&evs, &run_id, "workflow.stage")
            .iter()
            .any(|e| e["stage"] == "plan"),
        "{evs:#?}"
    );

    // `chat`: one read-only turn with no workspace instruction and no file events.
    let before = model.script.requests().len();
    model
        .script
        .push(MockReply::text("Here is how such a page would work."));
    let c = daemon.client();
    let conv2 = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv2,
        json!({"content": "Build a single-page HTML calculator", "workflow": "chat"}),
    )
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = model.script.requests();
    assert_eq!(reqs.len(), before + 1);
    let sent = reqs[before].to_string();
    assert!(
        !sent.contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION),
        "a chat turn gets no single-artifact instruction"
    );
    let evs = validate_and_read_trace(&root, &conv2);
    assert_no_workflow(&evs, &run_id);
    assert!(of_run(&evs, &run_id, "preview").is_empty());

    daemon.stop().await;
}

/// A coding request in the same setup still takes the full coding workflow: the fast path is
/// only for single standalone files.
#[tokio::test]
async fn engineering_requests_still_take_the_coding_workflow() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let project = cfg_project(&daemon.root);
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Fix the bug in src/lib.rs so answer() returns 42"}),
    )
    .await;
    assert_eq!(posted["workflow"], "coding", "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let evs = expect_coding_workflow(&daemon, &conv, &run_id).await;
    assert_eq!(of_run(&evs, &run_id, "workflow.start").len(), 1);

    daemon.stop().await;
}

/// A page *about* permissions that the agent wrote is never a refusal, however its reply
/// talks about write access and denied permissions.
#[tokio::test]
async fn subscription_agent_permissions_page_is_not_a_refusal() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    *exeat.sub_write.lock().unwrap() = Some(("permissions.html".into(), PAGE.into()));
    *exeat.sub_run_reply.lock().unwrap() = "Created `permissions.html`: a permissions matrix. \
Editors have write access and write permission; Viewers can't edit and get \"Permission denied\"; \
there is a 'grant permission' button."
        .into();
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let request = "Make a quick HTML file with a permissions matrix for editors and viewers";
    assert!(planloopd::artifact::looks_like_single_turn_artifact(
        request
    ));
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": request, "alias": "agent/claude"}),
    )
    .await;
    assert!(posted["workflow"].is_null(), "{posted}");
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");

    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    let changes = of_run(&evs, &run_id, "file.change");
    assert_eq!(
        changes
            .iter()
            .filter(|e| e["root"] == "project" && e["path"] == "permissions.html")
            .count(),
        1,
        "one file.change for the page: {changes:#?}"
    );
    let previews = of_run(&evs, &run_id, "preview");
    assert_eq!(
        previews.len(),
        1,
        "one preview, not one per path: {previews:#?}"
    );
    assert!(model.script.requests().is_empty());
    assert!(exeat.egress_requests.lock().unwrap().is_empty());

    daemon.stop().await;
}

/// An agent that answers about permissions in its reply, without writing a file, is not
/// reported as a write refusal: only real refusal phrasing is.
#[tokio::test]
async fn subscription_agent_inline_permissions_answer_is_not_a_refusal() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    *exeat.sub_run_reply.lock().unwrap() = "Here is the matrix. Admins have write access and \
write permission; Viewers can't edit or create files; Guests see Permission denied."
        .into();
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Make a quick HTML file with a permissions matrix for editors and viewers", "alias": "agent/claude"}),
    )
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(exeat.sub_run_requests.lock().unwrap().len(), 1);
    assert!(model.script.requests().is_empty());

    let evs = validate_and_read_trace(&root, &conv);
    assert!(of_run(&evs, &run_id, "file.change")
        .iter()
        .all(|e| e["root"] != "project"));
    assert!(of_run(&evs, &run_id, "preview").is_empty());

    daemon.stop().await;
}

/// exeat gone on the fast path: a subscription agent's request is refused with a clear
/// error; it never falls back to the HTTP model or a paid egress model, and never starts the
/// coding workflow.
#[tokio::test]
async fn subscription_agent_fast_path_with_exeat_unreachable_errors_without_fallback() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    // exeat stops and its socket goes away.
    drop(exeat_guard);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let c = daemon.client();
    let conv2 = conv.clone();
    let posted = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(
                &json!({"content": "Build a single-page HTML calculator", "alias": "agent/claude"}),
            ),
        )
    })
    .await;
    // Refused up front with a clear error: no run, no queued coding workflow.
    let err = posted.expect_err("an unreachable exeat cannot run agent/claude");
    assert!(
        err.contains("agent/claude") && err.contains("exeat"),
        "{err}"
    );
    if root
        .join("sessions")
        .join(&conv)
        .join("trace.jsonl")
        .exists()
    {
        let evs = validate_and_read_trace(&root, &conv);
        assert!(
            !evs.iter().any(|e| e["type"] == "workflow.start"),
            "{evs:#?}"
        );
    }
    assert!(exeat.sub_run_requests.lock().unwrap().is_empty());
    assert!(
        model.script.requests().is_empty(),
        "must not fall back to the HTTP model"
    );
    assert!(
        exeat.egress_requests.lock().unwrap().is_empty(),
        "must not fall back to a paid egress model"
    );

    daemon.stop().await;
}

// ---------- the decision step (crate::routes) ----------

/// A stand-in for `kip-connections route`: it keeps what it was asked and answers `route`,
/// after `delay` seconds.
fn fake_route_helper(dir: &Path, route: &str, delay: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("kip-connections");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = route ] || exit 2\ncat > \"{}/asked.json\"\nsleep {delay}\necho '{{\"route\":\"{route}\"}}'\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn decider_yaml(model_url: &str, proj: &Path, mcp: &Path) -> String {
    artifact_yaml(model_url, proj, mcp, "").replace(
        "auto_title: false",
        "auto_title: false\n  route_decider: true",
    )
}

/// Apple's model (here a stand-in helper) says a named page is real software work: the
/// coding workflow takes it. The helper was asked with the route table.
#[tokio::test]
async fn the_decision_step_can_send_a_named_page_to_the_workflow() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let helper = fake_route_helper(tmp.path(), "software_project", 0);
    // SAFETY: ENV_LOCK is held for the whole test.
    unsafe { std::env::set_var("KIP_CONNECTIONS_BIN", &helper) };
    let model = start_local_model().await;
    model.script.push(MockReply::text(
        "## Deliverables\n- `index.html`\n\n## Steps\n- [ ] Write index.html\n",
    ));
    write_cfg(&root, &decider_yaml(&model.base_url, &proj, &mcp));
    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Make me a page for my surf school with accounts, bookings and a database"}),
    )
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    expect_coding_workflow(&daemon, &conv, &run_id).await;
    let asked: Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("asked.json")).unwrap())
            .unwrap();
    assert_eq!(
        asked["routes"],
        json!(["chat", "one_off", "software_project"])
    );
    assert!(asked["instructions"]
        .as_str()
        .unwrap()
        .contains("one_off: Make or change one small thing"));
    assert!(asked["prompt"]
        .as_str()
        .unwrap()
        .contains("Message: Make me a page for my surf school"));
    unsafe { std::env::remove_var("KIP_CONNECTIONS_BIN") };
    daemon.stop().await;
}

/// The decision never orders a file nobody named: "one_off" for a grocery list is answered in
/// the chat. A slow helper is not waited for: the fixed rules decide and the page is made.
#[tokio::test]
async fn the_decision_step_never_orders_an_unnamed_file_and_never_holds_a_message_up() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(&root, &decider_yaml(&model.base_url, &proj, &mcp));
    let daemon = Daemon::start(&root).await;

    let helper = fake_route_helper(tmp.path(), "one_off", 0);
    unsafe { std::env::set_var("KIP_CONNECTIONS_BIN", &helper) };
    model
        .script
        .push(MockReply::text("Tortillas, beef, cheese, salsa, limes."));
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Make me a grocery list for tacos", "client": "kip"}),
    )
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = model.script.requests();
    let last_user = reqs.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()
        .clone();
    assert!(!user_text(&last_user).contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION));
    assert!(
        tmp.path().join("asked.json").exists(),
        "the helper was asked"
    );

    // A helper slower than its time limit isn't waited for: the chat's own model answers the
    // question instead, and the page is made.
    let slow = fake_route_helper(tmp.path(), "chat", 20);
    unsafe { std::env::set_var("KIP_CONNECTIONS_BIN", &slow) };
    model.script.push(MockReply::text("one_off"));
    model.script.push(MockReply::tool(
        "files__write",
        json!({"path": "index.html", "content": PAGE}),
    ));
    model.script.push(MockReply::text("I made `index.html`."));
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let started = std::time::Instant::now();
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Make me a quick html page to split this bill", "client": "kip"}),
    )
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "waited {:?}",
        started.elapsed()
    );
    assert!(root
        .join("workspaces")
        .join(&conv)
        .join("index.html")
        .exists());
    unsafe { std::env::remove_var("KIP_CONNECTIONS_BIN") };
    daemon.stop().await;
}

/// Without Apple's model, the conversation's own API model answers the same question first.
#[tokio::test]
async fn without_apples_model_the_chats_own_model_decides() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    unsafe { std::env::set_var("KIP_CONNECTIONS_BIN", tmp.path().join("no-such-helper")) };
    let model = start_local_model().await;
    model.script.push(MockReply::text("chat"));
    model
        .script
        .push(MockReply::text("He and I go to the store."));
    write_cfg(&root, &decider_yaml(&model.base_url, &proj, &mcp));
    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": "Fix the grammar in this sentence: me and him goes to the store"}),
    )
    .await;
    let run_id = posted["run"].as_str().unwrap().to_string();
    let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert!(run["workflow"].is_null(), "{run}");
    let reqs = model.script.requests();
    assert_eq!(reqs.len(), 2, "the routing question, then the answer");
    assert!(reqs[0]
        .to_string()
        .contains("Decide how an assistant should handle a message"));
    assert!(
        reqs[0]["tools"].as_array().is_none_or(|t| t.is_empty()),
        "no tools for the question"
    );
    let evs = validate_and_read_trace(&root, &conv);
    assert_no_workflow(&evs, &run_id);
    unsafe { std::env::remove_var("KIP_CONNECTIONS_BIN") };
    daemon.stop().await;
}

// ---------- skills (kip#36, kip#167) ----------

/// The receipt test's request, word for word.
const SPLIT_THIS_BILL: &str = "Make a web page that splits this bill up and lets me check of which items I\u{2019}m paying for. If you see multiple qty of something then split into individual line items. For each item give me a slider to pick the % I owe so I can pay for a percentage of an appetizer if I want to";

fn small_receipt(total: f64) -> Value {
    json!({"skill": "split-the-check", "data": {
        "place": "Harbor Grill",
        "items": [{"name": "Fish tacos", "qty": 2, "amount": 31}, {"name": "Lemonade", "qty": 1, "amount": 4.5}],
        "subtotal": 35.5, "tax": 2.75, "total": total
    }})
}

/// A receipt photo and "split this bill" goes straight to the skill: nobody is asked which
/// route it is, the sums are checked, and code makes the page. With the skill off the model
/// writes the page as it always did.
#[tokio::test]
async fn a_receipt_photo_uses_the_split_the_check_skill() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, _exeat) = start_mock_exeat(tmp.path(), vec![]).await;
    let model = start_local_model().await;
    write_cfg(&root, &decider_yaml(&model.base_url, &proj, &mcp));
    // Would send the request to the coding workflow, if it were asked.
    let helper = fake_route_helper(tmp.path(), "software_project", 0);
    unsafe { std::env::set_var("KIP_CONNECTIONS_BIN", &helper) };
    let daemon = Daemon::start(&root).await;

    for (content, off) in [
        (SPLIT_THIS_BILL, false),
        ("split this check", false),
        (SPLIT_THIS_BILL, true),
    ] {
        let _ = std::fs::remove_file(tmp.path().join("asked.json"));
        let c = daemon.client();
        let listed = blocking(move || {
            c.call(
                "PUT",
                "/v1/skills/split-the-check",
                Some(&json!({"on": !off})),
            )
            .unwrap()
        })
        .await;
        assert_eq!(listed["skills"][0]["on"], !off, "{listed}");
        if off {
            // The one-off path, with the rules alone.
            unsafe { std::env::remove_var("KIP_CONNECTIONS_BIN") };
            model.script.push(MockReply::text("one_off"));
            model.script.push(MockReply::tool(
                "files__write",
                json!({"path": "index.html", "content": PAGE}),
            ));
            model.script.push(MockReply::text("I made `index.html`."));
        } else {
            model.script.push(MockReply::tool(
                "skill__open",
                json!({"name": "split-the-check"}),
            ));
            model
                .script
                .push(MockReply::tool("skill__page", small_receipt(39.25)));
            model
                .script
                .push(MockReply::tool("skill__page", small_receipt(38.25)));
            model.script.push(MockReply::text("It's ready."));
        }
        let before = model.script.requests().len();
        let c = daemon.client();
        let conv = blocking(move || c.create_conversation().unwrap()).await;
        let att = upload_receipt(daemon.socket.clone(), conv.clone()).await;
        let posted = post_message(
            &daemon,
            &conv,
            json!({"content": content, "attachments": [att], "client": "kip"}),
        )
        .await;
        let run_id = posted["run"].as_str().unwrap().to_string();
        let run = wait_for_run_end(daemon.client(), run_id.clone()).await;
        assert_eq!(run["state"], "success", "{run}");
        let reqs = model.script.requests()[before..].to_vec();
        let evs = validate_and_read_trace(&root, &conv);
        assert_no_workflow(&evs, &run_id);
        let previews = of_run(&evs, &run_id, "preview");
        assert_eq!(previews.len(), 1, "{previews:?}");
        let ws = root.join("workspaces").join(&conv);
        let offered = reqs.last().unwrap()["tools"].to_string();
        if off {
            assert_eq!(previews[0]["path"], "index.html");
            assert!(!offered.contains("skill__page"), "{offered}");
            assert!(!reqs.last().unwrap().to_string().contains("split-the-check"));
            continue;
        }
        assert!(
            !tmp.path().join("asked.json").exists(),
            "nothing was left to decide"
        );
        assert_eq!(reqs.len(), 4);
        let asked = reqs[0]["messages"].as_array().unwrap().last().unwrap();
        let asked = user_text(asked);
        assert!(
            asked.contains("[Skill]") && asked.contains("skill__open"),
            "{asked}"
        );
        assert!(
            !asked.contains(planloopd::artifact::SINGLE_ARTIFACT_INSTRUCTION),
            "{asked}"
        );
        let said = |i: usize| {
            reqs[i]["messages"].as_array().unwrap().last().unwrap()["content"].to_string()
        };
        assert!(said(1).contains("# Split the check"), "{}", said(1));
        assert!(
            said(2).contains("the total says 39.25 (1.00 missing)"),
            "{}",
            said(2)
        );
        assert_eq!(previews[0]["path"], "split-the-check-harbor-grill.html");
        assert_eq!(previews[0]["title"], "Split the check: Harbor Grill");
        let page = std::fs::read_to_string(ws.join("split-the-check-harbor-grill.html")).unwrap();
        assert!(page.contains("Fish tacos") && page.contains("type: \"range\""));
        let changes = of_run(&evs, &run_id, "file.change");
        assert!(
            changes.iter().any(|e| e["path"] == "split-the-check-harbor-grill.html" && e["root"] == "project"),
            "{changes:?}"
        );
    }
    unsafe { std::env::remove_var("KIP_CONNECTIONS_BIN") };
    daemon.stop().await;
}

/// On a Claude plan the skills are in the prompt, which stays within what the agent takes, and
/// the request is pointed to its skill.
#[tokio::test]
async fn a_claude_plan_hears_of_the_skills() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let mcp = write_mock_exeat_mcp(tmp.path());
    let (_exeat_guard, exeat) =
        start_mock_exeat_with_agents(tmp.path(), vec!["openrouter"], vec!["claude"]).await;
    *exeat.sub_run_reply.lock().unwrap() = "It's ready.".into();
    exeat
        .bridge
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let model = start_local_model().await;
    write_cfg(&root, &artifact_yaml(&model.base_url, &proj, &mcp, ""));
    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let att = upload_receipt(daemon.socket.clone(), conv.clone()).await;
    let posted = post_message(
        &daemon,
        &conv,
        json!({"content": SPLIT_THIS_BILL, "attachments": [att], "client": "kip", "alias": "agent/claude"}),
    )
    .await;
    let run = wait_for_run_end(daemon.client(), posted["run"].as_str().unwrap().into()).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = exeat.sub_run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "{reqs:#?}");
    let prompt = reqs[0]["prompt"].as_str().unwrap();
    assert!(
        prompt.len() <= planloopd::tools::MAX_TASK_BYTES,
        "{}",
        prompt.len()
    );
    assert!(prompt.contains("[Skill]"), "{prompt}");
    for name in [
        "split-the-check",
        "plan-dinners",
        "plan-my-week",
        "read-this-for-me",
        "write-a-reply",
        "compare-before-buying",
    ] {
        assert!(prompt.contains(&format!("- {name}: ")), "{name}: {prompt}");
    }
    assert!(prompt.contains(SPLIT_THIS_BILL), "{prompt}");
    daemon.stop().await;
}
