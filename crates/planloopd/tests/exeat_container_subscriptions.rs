//! E2E tests for #101: subscription agy and claude turns run inside exeat containers with mcp_bridge.
//!
//! E2E tests for subscription-backed coding-agent models (agent/claude, agent/codex,
//! agent/grok, agent/agy) surfaced in GET /v1/models, selectable as default or
//! per-conversation overrides, and running main chat turns through exeat with streaming
//! output deltas, approval bridging, and error handling.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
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
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot};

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
    events: broadcast::Sender<Value>,
    sessions: Arc<Mutex<Vec<MockSession>>>,
    run_requests: Arc<Mutex<Vec<Value>>>,
    approved_ids: Arc<Mutex<Vec<String>>>,
    next_exit_code: Arc<Mutex<i64>>,
    require_approval: Arc<Mutex<bool>>,
    stop_delay_ms: Arc<Mutex<u64>>,
    stop_called: Arc<Mutex<Vec<String>>>,
    /// Every ask to remove a log; the first is answered 409, as for a sandbox still ending.
    log_removals: Arc<Mutex<Vec<String>>>,
    hold_until_cancel: Arc<Mutex<bool>>,
    close_sse: broadcast::Sender<()>,
}

impl MockExeat {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            events: tx,
            sessions: Default::default(),
            run_requests: Default::default(),
            approved_ids: Default::default(),
            next_exit_code: Arc::new(Mutex::new(0)),
            require_approval: Arc::new(Mutex::new(true)),
            stop_delay_ms: Arc::new(Mutex::new(0)),
            stop_called: Default::default(),
            log_removals: Default::default(),
            hold_until_cancel: Arc::new(Mutex::new(false)),
            close_sse: broadcast::channel(8).0,
        }
    }
}

static HEALTH_CAPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SETUP_BRIDGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Pre-subscription-profile exeat: no subscription_signed_in field anywhere.
static LEGACY_SETUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HEALTH_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SETUP_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// When set, /v1/health and /v1/setup answer 500.
static PROBE_500: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Claude MCP config captured while the turn runs (the temp dir is removed afterwards).
static CLAUDE_CFG: Mutex<Option<Value>> = Mutex::new(None);

async fn health() -> Response {
    HEALTH_HITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if PROBE_500.load(std::sync::atomic::Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
    }
    let caps = HEALTH_CAPS.lock().unwrap().clone();
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "session": "ses_sub",
        "capabilities": caps,
        "egress": {"providers": []}
    }))
    .into_response()
}

async fn setup() -> Response {
    SETUP_HITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if PROBE_500.load(std::sync::atomic::Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
    }
    axum::Json(json!({
        "ready": true,
        "agents": [
            if LEGACY_SETUP.load(std::sync::atomic::Ordering::SeqCst) {
                json!({"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription"})
            } else {
                json!({"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription", "subscription_signed_in": true})
            },
            {"name": "codex", "description": "OpenAI Codex CLI", "available": true, "auth": "subscription"},
            {"name": "grok", "description": "Grok Build", "available": true, "auth": "none"},
            if LEGACY_SETUP.load(std::sync::atomic::Ordering::SeqCst) {
                json!({"name": "agy", "description": "Antigravity", "available": true, "auth": "subscription"})
            } else {
                json!({"name": "agy", "description": "Antigravity", "available": false, "auth": "none", "subscription_signed_in": true})
            }
        ],
        "mcp_bridge": SETUP_BRIDGE.load(std::sync::atomic::Ordering::SeqCst)
    }))
    .into_response()
}

async fn addons() -> Response {
    axum::Json(json!({
        "agents": [
            {"name": "claude", "title": "Claude Code", "installed": true, "signed_in": true},
            {"name": "codex", "title": "Codex", "installed": true, "signed_in": true}
        ],
        "addons": []
    }))
    .into_response()
}

async fn events_sse(State(st): State<MockExeat>) -> Response {
    let rx = st.events.subscribe();
    let close = st.close_sse.subscribe();
    let stream = stream::unfold((rx, close), |(mut rx, mut close)| async move {
        loop {
            let got = tokio::select! {
                g = rx.recv() => g,
                _ = close.recv() => return None,
            };
            match got {
                Ok(v) => {
                    let msg = format!(
                        "data: {v}

"
                    );
                    return Some((Ok::<Bytes, Infallible>(Bytes::from(msg)), (rx, close)));
                }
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

/// The words exeat refuses a task with that is over its limit (`validate_prompt`).
fn over_the_limit(bytes: usize) -> Response {
    let error = format!("the task is {bytes} bytes; the limit is 8192");
    (StatusCode::BAD_REQUEST, axum::Json(json!({"error": error}))).into_response()
}

/// The text of `/attachments/message.txt` in the latest run that had one.
static LONG_MESSAGE: Mutex<Option<String>> = Mutex::new(None);
/// Refuse the next run as exeat does a task that is too long.
static REFUSE_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn start_run(State(st): State<MockExeat>, axum::Json(body): axum::Json<Value>) -> Response {
    st.run_requests.lock().unwrap().push(body.clone());
    let bytes = body["prompt"].as_str().unwrap_or("").len();
    if bytes > 8 * 1024 {
        return over_the_limit(bytes);
    }
    if REFUSE_NEXT.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return over_the_limit(8237);
    }
    if let Some(src) = body["mounts"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["target"] == "/attachments"))
        .and_then(|m| m["source"].as_str())
    {
        if let Ok(text) = std::fs::read_to_string(Path::new(src).join("message.txt")) {
            *LONG_MESSAGE.lock().unwrap() = Some(text);
        }
    }
    if let Some(m) = body["mounts"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["target"] == "/run/planloop-mcp"))
    {
        if let Some(src) = m["source"].as_str() {
            if let Ok(bytes) = std::fs::read(Path::new(src).join("claude-mcp.json")) {
                *CLAUDE_CFG.lock().unwrap() = serde_json::from_slice(&bytes).ok();
            }
        }
    }
    let agent = body["agent"].as_str().unwrap_or("claude").to_string();
    let n = st.run_requests.lock().unwrap().len();
    let sbx = format!("sbx_test{n:04}");
    let exit_code = *st.next_exit_code.lock().unwrap();
    let need_approval = *st.require_approval.lock().unwrap();

    st.sessions.lock().unwrap().push(MockSession {
        id: sbx.clone(),
        status: "running".into(),
        agent: agent.clone(),
        exit_code: None,
        log: String::new(),
    });

    let prompt = body["prompt"].as_str().unwrap_or("").to_string();
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if need_approval {
            let _ = st2.events.send(json!({
                "type": "approval",
                "approval": {
                    "id": "ap_deadbeef",
                    "sandbox": sbx2,
                    "label": "git push origin main",
                    "state": "pending"
                }
            }));
            for _ in 0..100 {
                if st2
                    .approved_ids
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|id| id == "ap_deadbeef")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        if *st2.hold_until_cancel.lock().unwrap() {
            let _ = st2.events.send(json!({
                "type": "approval",
                "approval": {
                    "id": "ap_beef0001",
                    "sandbox": sbx2,
                    "label": "deploy to prod",
                    "state": "pending"
                }
            }));
            for _ in 0..200 {
                if st2.stop_called.lock().unwrap().iter().any(|id| id == &sbx2) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut list = st2.sessions.lock().unwrap();
            if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
                s.exit_code = Some(130);
                s.status = "exited".into();
            }
            return;
        }
        let set_log = |st: &MockExeat, id: &str, text: &str, done: bool| {
            let mut list = st.sessions.lock().unwrap();
            if let Some(s) = list.iter_mut().find(|s| s.id == id) {
                s.log = text.into();
                if done {
                    s.exit_code = Some(0);
                    s.status = "exited".into();
                }
            }
        };
        if prompt.contains("file-link-case") {
            let full = "Here is [expenses.csv](file:///Users/toddw/Code/p/.kip/uploads/expenses.csv) and [surfboard.md](file:///Users/toddw/Musterbook/memory/surfboard.md).\nSaved file:///Users/toddw/a/out.csv. See [site](https://example.com)\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Check file\",\"in_minutes\":30}]]\n";
            let cuts = [12usize, 30, 36, 60, 111, 140, 175];
            let mut prev = 0;
            for c in cuts.iter().copied().chain(std::iter::once(full.len())) {
                let _ = st2
                    .events
                    .send(json!({"type": "output", "sandbox": sbx2, "delta": &full[prev..c]}));
                prev = c;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            set_log(&st2, &sbx2, full, true);
            return;
        }
        if prompt.contains("pem-case") {
            for chunk in [
                "here is the key:\n-----BEGIN RSA PRIVATE",
                " KEY-----\nAAAABBBBCCCCDDDD\nEEEE",
                "FFFFGGGGHHHH\nIIIIJJJJKKKKLLLL\n-----",
                "END RSA PRIV",
                "ATE KEY--",
                "---\nafter the key done",
            ] {
                let _ = st2
                    .events
                    .send(json!({"type": "output", "sandbox": sbx2, "delta": chunk}));
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            set_log(&st2, &sbx2, "", true);
            return;
        }
        if prompt.contains("drop-sse-case") {
            let _ = st2
                .events
                .send(json!({"type": "output", "sandbox": sbx2, "delta": "first chunk "}));
            set_log(&st2, &sbx2, "first chunk ", false);
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = st2.close_sse.send(());
            tokio::time::sleep(Duration::from_millis(300)).await;
            set_log(&st2, &sbx2, "first chunk second part ", false);
            tokio::time::sleep(Duration::from_millis(1300)).await;
            set_log(&st2, &sbx2, "first chunk second part third part", false);
            tokio::time::sleep(Duration::from_millis(1300)).await;
            set_log(&st2, &sbx2, "first chunk second part third part", true);
            return;
        }
        if exit_code == 0 {
            // Foreign-sandbox and missing-sandbox output events must be ignored!
            let _ = st2.events.send(json!({
                "type": "output",
                "sandbox": "sbx_foreign99",
                "delta": "FOREIGN_SANDBOX_LEAK "
            }));
            let _ = st2.events.send(json!({
                "type": "output",
                "delta": "UNSCOPED_EVENT_LEAK "
            }));
            // Split ANSI escape + split Anthropic secret across chunks!
            let _ = st2.events.send(json!({
                "type": "output",
                "sandbox": sbx2,
                "delta": "Hello \u{1b}["
            }));
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = st2.events.send(json!({
                "type": "output",
                "sandbox": sbx2,
                "delta": "32mfrom \u{1b}[0m"
            }));
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = st2.events.send(json!({
                "type": "output",
                "sandbox": sbx2,
                "delta": "token=sk-ant-api03-"
            }));
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = st2.events.send(json!({
                "type": "output",
                "sandbox": sbx2,
                "delta": format!("1234567890abcdef1234567890abcdef {agent} subscription!")
            }));
            // Keep running briefly so SSE subscriber observes live deltas BEFORE exit.
            tokio::time::sleep(Duration::from_millis(120)).await;
            let mut list = st2.sessions.lock().unwrap();
            if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
                s.log = "SHOULD_NOT_OVERRIDE_STREAMED_REPLY".into();
                s.exit_code = Some(0);
                s.status = "exited".into();
            }
        } else {
            let _ = st2.events.send(json!({
                "type": "approval",
                "approval": {
                    "id": "ap_cafe1234",
                    "sandbox": sbx2,
                    "label": "rm -rf /",
                    "state": "pending"
                }
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut list = st2.sessions.lock().unwrap();
            if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
                s.log = "fatal: permission denied".into();
                s.exit_code = Some(exit_code);
                s.status = "exited".into();
            }
        }
    });

    axum::Json(json!({"id": sbx, "status": "running"})).into_response()
}

async fn list_sessions(State(st): State<MockExeat>) -> Response {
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

async fn session_log(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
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

async fn remove_log(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let mut asked = st.log_removals.lock().unwrap();
    asked.push(id);
    let status = if asked.len() == 1 {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    };
    (status, axum::Json(json!({}))).into_response()
}

async fn stop_session(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let delay = *st.stop_delay_ms.lock().unwrap();
    if delay > 0 {
        // Send a late pending approval while stopping to verify planloopd ignores it.
        let _ = st.events.send(json!({
            "type": "approval",
            "approval": {
                "id": "ap_beef0002",
                "sandbox": id,
                "label": "late approval while stopping",
                "state": "pending"
            }
        }));
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    st.stop_called.lock().unwrap().push(id);
    axum::Json(json!({"ok": true})).into_response()
}

async fn approve_exeat(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    st.approved_ids.lock().unwrap().push(id.clone());
    let _ = st.events.send(json!({
        "type": "approval",
        "approval": {
            "id": id,
            "state": "approved"
        }
    }));
    axum::Json(json!({"ok": true})).into_response()
}

async fn start_mock_exeat(sock: &Path) -> MockExeat {
    let st = MockExeat::new();
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/setup", get(setup))
        .route("/v1/addons", get(addons))
        .route("/v1/events", get(events_sse))
        .route("/v1/runs", post(start_run))
        .route("/v1/sessions", get(list_sessions).post(start_run))
        .route("/v1/sessions/{id}/log", get(session_log).delete(remove_log))
        .route("/v1/sessions/{id}/stop", post(stop_session))
        .route("/v1/approvals/{id}/approve", post(approve_exeat))
        .with_state(st.clone());
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    st
}

struct Daemon {
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        let paths = Paths::under(root);
        let (tx, rx) = oneshot::channel::<()>();
        let sock = paths.socket.clone();
        let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
            let _ = rx.await;
        }));
        for _ in 0..2400 {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Daemon {
            socket: sock,
            stop: Some(tx),
            handle,
        }
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), &mut self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn call(sock: PathBuf, method: &str, path: &str, body: Option<Value>) -> Value {
    let (m, p) = (method.to_string(), path.to_string());
    tokio::task::spawn_blocking(move || Client::new(sock).call(&m, &p, body.as_ref()).unwrap())
        .await
        .unwrap()
}

async fn new_conv(sock: PathBuf, alias: &str) -> String {
    let conv = call(sock.clone(), "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = call(
        sock,
        "PUT",
        &format!("/v1/conversations/{conv}/model"),
        Some(json!({"alias": alias})),
    )
    .await;
    assert!(r["alias"] == alias || r["model"] == alias, "{r}");
    conv
}

async fn post_and_wait(sock: PathBuf, conv: &str, body: Value) -> Value {
    let run = call(
        sock.clone(),
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(body),
    )
    .await["run"]
        .as_str()
        .unwrap()
        .to_string();
    for _ in 0..500 {
        let r = call(sock.clone(), "GET", &format!("/v1/runs/{run}"), None).await;
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("run did not finish");
}

/// Posts a message and waits for the run; if planloopd refuses the message outright (non-2xx),
/// returns that error body instead.
async fn post_and_wait_or_refusal(sock: PathBuf, conv: &str, body: Value) -> Value {
    let (s2, c2, b2) = (sock.clone(), conv.to_string(), body.clone());
    let posted = tokio::task::spawn_blocking(move || {
        Client::new(s2).call(
            "POST",
            &format!("/v1/conversations/{c2}/messages"),
            Some(&b2),
        )
    })
    .await
    .unwrap();
    match posted {
        Ok(v) => {
            let run = v["run"].as_str().unwrap().to_string();
            for _ in 0..500 {
                let r = call(sock.clone(), "GET", &format!("/v1/runs/{run}"), None).await;
                let st = r["state"].as_str().unwrap_or("");
                if st != "running" && st != "queued" {
                    return r;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            panic!("run did not finish");
        }
        Err(e) => json!({"state": "refused", "error": e}),
    }
}

fn write_cfg(root: &Path, default: &str) {
    let mb = root.join("mock_mb.py");
    std::fs::write(
        &mb,
        r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    if req.get("id") is None:
        continue
    m = req.get("method")
    if m == "initialize":
        res = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "musterbook", "version": "0.1"}}
    elif m == "tools/list":
        res = {"tools": [{"name": "memory.read", "description": "Read", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True}}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&mb, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = format!(
        "schema: 1\nmodels:\n  default: {default}\n  aliases:\n    local/qwen3: {{ base_url: \"http://127.0.0.1:11434/v1\", model: qwen3 }}\ntools:\n  mcp_servers:\n    musterbook:\n      command: {}\n      args: []\n      trust: host\n",
        serde_json::to_string(&mb.to_string_lossy()).unwrap()
    );
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
}

/// Host `agy` that records if planloopd ever spawns it directly.
fn host_agy_trap(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let marker = root.join("host_agy_spawned");
    let bin = root.join("host-agy-trap");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\ntouch '{}'\
echo trap\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    unsafe {
        std::env::set_var("PLANLOOP_AGY_BIN", &bin);
    }
    marker
}

#[tokio::test]
async fn subscription_container_contract_chat_turns() {
    let _g = ENV_LOCK.lock().await;
    LEGACY_SETUP.store(false, std::sync::atomic::Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    // mcp_bridge advertised ONLY via /v1/setup "mcp_bridge": true (health lacks it).
    HEALTH_CAPS.lock().unwrap().clear();
    SETUP_BRIDGE.store(true, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    let marker = host_agy_trap(&root);
    write_cfg(&root, "agent/agy");
    let d = Daemon::start(&root).await;

    // Discovery: signed-in containerized agy is offered through exeat.
    let models = call(d.socket.clone(), "GET", "/v1/models", None).await;
    assert!(
        models["subscription_agents"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x["alias"] == "agent/agy")),
        "{models}"
    );

    // 1. agy chat turn.
    let conv = new_conv(d.socket.clone(), "agent/agy").await;
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "hello there"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    let req = &reqs[0];
    assert_eq!(req["agent"], "agy", "{req}");
    assert_eq!(req["auth"], "subscription", "{req}");
    assert_eq!(req["mcp_bridge_name"], "planloop", "{req}");
    assert!(
        req["mcp_bridge_socket"]
            .as_str()
            .is_some_and(|s| s.starts_with('/')),
        "{req}"
    );
    assert_eq!(
        req["model"], "gemini-4-neon-medium",
        "bare agent/agy chat default: {req}"
    );
    let cmd = req["command"].to_string();
    assert!(!cmd.contains("strict") && !cmd.contains("sandbox"), "{req}");
    assert!(
        cmd.contains("--disable-slash-commands")
            && cmd.contains("write_file(*)")
            && cmd.contains("command(*)"),
        "agy chat turns must disable slash commands (/goal) and deny writes/shell: {req}"
    );
    assert!(!marker.exists(), "host agy must never be spawned");

    // 2. agy chat turn with an image attachment.
    let png: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let att = planloopd::attachments::store(
        &Paths::under(&root),
        &conv,
        "receipt.png",
        Some("image/png"),
        &png,
    )
    .unwrap();
    let fin = post_and_wait(
        d.socket.clone(),
        &conv,
        json!({"content": "What is on this receipt?", "attachments": [att.id]}),
    )
    .await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    let req = &reqs[1];
    let m = req["mounts"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["target"] == "/attachments"))
        .unwrap_or_else(|| panic!("missing /attachments mount: {req}"));
    assert_eq!(m["readonly"], true, "{req}");
    let prompt = req["prompt"].as_str().unwrap();
    assert!(prompt.contains("/attachments/1_receipt.png"), "{prompt}");
    assert!(
        !prompt.contains(m["source"].as_str().unwrap()),
        "prompt must not leak host staged path: {prompt}"
    );
    assert!(!req["command"].to_string().contains("add-dir"), "{req}");

    // 3. claude chat turn.
    let conv_c = new_conv(d.socket.clone(), "agent/claude").await;
    let fin = post_and_wait(
        d.socket.clone(),
        &conv_c,
        json!({"content": "hello claude"}),
    )
    .await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "{reqs:?}");
    let req = &reqs[2];
    assert_eq!(req["agent"], "claude", "{req}");
    assert_eq!(req["auth"], "subscription", "{req}");
    assert_eq!(req["mcp_bridge_name"], "planloop", "{req}");
    assert!(req["mcp_bridge_socket"].as_str().is_some(), "{req}");
    let cmd: Vec<String> = req["command"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let i = cmd
        .iter()
        .position(|a| a == "--mcp-config")
        .unwrap_or_else(|| panic!("{req}"));
    assert_eq!(cmd[i + 1], "/run/planloop-mcp/claude-mcp.json", "{req}");
    let m = req["mounts"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["target"] == "/run/planloop-mcp"))
        .unwrap_or_else(|| panic!("missing claude config mount: {req}"));
    assert_eq!(m["readonly"], true, "{req}");
    let cfg = CLAUDE_CFG
        .lock()
        .unwrap()
        .clone()
        .expect("claude-mcp.json captured");
    assert_eq!(
        cfg["mcpServers"]["planloop"]["command"], "/usr/local/bin/exeat-mcp-relay",
        "{cfg}"
    );
    assert_eq!(
        cfg["mcpServers"]["planloop"]["args"],
        json!(["--socket", "/run/exeat/mcp-bridge.sock"]),
        "{cfg}"
    );
    assert!(!marker.exists(), "host agy must never be spawned");

    d.stop().await;
    unsafe {
        std::env::remove_var("PLANLOOP_AGY_BIN");
    }
}

#[tokio::test]
async fn mcp_bridge_detected_from_health_capability_only() {
    let _g = ENV_LOCK.lock().await;
    LEGACY_SETUP.store(false, std::sync::atomic::Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    *HEALTH_CAPS.lock().unwrap() = vec!["mcp_bridge".to_string()];
    SETUP_BRIDGE.store(false, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    write_cfg(&root, "agent/agy");
    let d = Daemon::start(&root).await;
    let conv = new_conv(d.socket.clone(), "agent/agy").await;
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "hello"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs[0]["mcp_bridge_name"], "planloop", "{reqs:?}");
    // The turn had Kip's tools, so its log could hold what they read: planloopd has it removed,
    // asking again while the sandbox is still ending (exeat#77).
    for _ in 0..50 {
        if ex.log_removals.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let first = ex.sessions.lock().unwrap()[0].id.clone();
    assert_eq!(
        *ex.log_removals.lock().unwrap(),
        vec![first.clone(), first],
        "the log goes once the answer is read"
    );

    // Neither endpoint advertises the bridge: no bridge fields are sent.
    HEALTH_CAPS.lock().unwrap().clear();
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "again"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert!(reqs[1].get("mcp_bridge_socket").is_none(), "{reqs:?}");
    assert_eq!(reqs[1]["auth"], "subscription", "{reqs:?}");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        ex.log_removals.lock().unwrap().len(),
        2,
        "a turn without tools keeps its log"
    );
    d.stop().await;
}

/// Backward compatibility (#101): "auth": "subscription" is sent only when exeat advertises
/// subscription/bridge support. Older exeat rejects it with 400, so pre-profile exeat gets no
/// auth field.
#[tokio::test]
async fn auth_subscription_only_when_exeat_advertises_support() {
    use std::sync::atomic::Ordering::SeqCst;
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    write_cfg(&root, "agent/claude");
    let d = Daemon::start(&root).await;

    // Pre-profile exeat: available, no subscription_signed_in, no mcp_bridge.
    LEGACY_SETUP.store(true, SeqCst);
    SETUP_BRIDGE.store(false, SeqCst);
    HEALTH_CAPS.lock().unwrap().clear();
    let conv = new_conv(d.socket.clone(), "agent/claude").await;
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "legacy"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let conv_a = new_conv(d.socket.clone(), "agent/agy").await;
    let fin = post_and_wait(d.socket.clone(), &conv_a, json!({"content": "legacy agy"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    for r in &reqs {
        assert!(
            r.get("auth").is_none(),
            "pre-profile exeat must not receive auth: {r}"
        );
    }

    // Post-profile exeat: subscription_signed_in present.
    LEGACY_SETUP.store(false, SeqCst);
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "new"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    // Only /v1/setup mcp_bridge: true.
    LEGACY_SETUP.store(true, SeqCst);
    SETUP_BRIDGE.store(true, SeqCst);
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "setup bridge"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    // Only /v1/health mcp_bridge capability.
    SETUP_BRIDGE.store(false, SeqCst);
    *HEALTH_CAPS.lock().unwrap() = vec!["mcp_bridge".to_string()];
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "health bridge"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let reqs = ex.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 5, "{reqs:?}");
    for r in &reqs[2..] {
        assert_eq!(r["auth"], "subscription", "{r}");
    }
    d.stop().await;
}

/// Bosun review on PR #102: a capability probe failure (500 or unreachable exeat) fails the
/// turn with a clear error instead of silently falling back to legacy/API-key mode, and each
/// turn probes /v1/health and /v1/setup exactly once.
#[tokio::test]
async fn capability_probe_failure_fails_turn_and_probes_once_per_turn() {
    use std::sync::atomic::Ordering::SeqCst;
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    write_cfg(&root, "agent/claude");
    LEGACY_SETUP.store(false, SeqCst);
    SETUP_BRIDGE.store(true, SeqCst);
    HEALTH_CAPS.lock().unwrap().clear();
    PROBE_500.store(false, SeqCst);
    let trap = host_agy_trap(&root);
    let d = Daemon::start(&root).await;
    let conv = new_conv(d.socket.clone(), "agent/claude").await;

    // Healthy exeat: one probe per turn.
    HEALTH_HITS.store(0, SeqCst);
    SETUP_HITS.store(0, SeqCst);
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "probe once"})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    let (h, st) = (HEALTH_HITS.load(SeqCst), SETUP_HITS.load(SeqCst));
    assert_eq!(
        (h, st),
        (1, 1),
        "expected one /v1/health and one /v1/setup per turn"
    );
    assert_eq!(ex.run_requests.lock().unwrap().len(), 1);

    // exeat answers 500 on the probe: the turn fails and no session is started.
    PROBE_500.store(true, SeqCst);
    let fin =
        post_and_wait_or_refusal(d.socket.clone(), &conv, json!({"content": "probe 500"})).await;
    assert_ne!(fin["state"], "success", "{fin}");
    assert!(
        fin.to_string().contains("capability probe failed"),
        "turn must report the probe failure: {fin}"
    );
    assert_eq!(
        ex.run_requests.lock().unwrap().len(),
        1,
        "no session may start after a failed probe"
    );
    PROBE_500.store(false, SeqCst);

    // exeat unreachable: the turn fails too.
    std::fs::remove_file(&exeat_sock).unwrap();
    let fin =
        post_and_wait_or_refusal(d.socket.clone(), &conv, json!({"content": "unreachable"})).await;
    assert_ne!(fin["state"], "success", "{fin}");
    assert!(!trap.exists(), "host agy must never be spawned");
    d.stop().await;
}

/// The smallest picture there is.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// #177: a long chat with a photo in it keeps answering, a chat that was refused once answers
/// the next time, and #178: a message too long for a task goes along whole.
#[tokio::test]
async fn a_long_chat_with_a_photo_keeps_answering() {
    let _g = ENV_LOCK.lock().await;
    LEGACY_SETUP.store(false, std::sync::atomic::Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    HEALTH_CAPS.lock().unwrap().clear();
    SETUP_BRIDGE.store(true, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    write_cfg(&root, "agent/claude");
    let d = Daemon::start(&root).await;
    let conv = new_conv(d.socket.clone(), "agent/claude").await;

    let mut ids = Vec::new();
    for name in ["Küchenplan für die Wohnung.png", "台所の写真.png"] {
        let att = planloopd::attachments::store(
            &Paths::under(&root),
            &conv,
            name,
            Some("image/png"),
            PNG,
        )
        .unwrap();
        ids.push(att.id);
    }
    let body = json!({"content": "Which shelf fits this kitchen?", "attachments": ids});
    let fin = post_and_wait(d.socket.clone(), &conv, body).await;
    assert_eq!(fin["state"], "success", "{fin}");

    // Different lengths, so what's trimmed leaves a different gap each time.
    for i in 0..10usize {
        let text = format!(
            "Question {i} about the shelf: {}",
            "größer ".repeat(60 + i * 9)
        );
        let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": text})).await;
        assert_eq!(fin["state"], "success", "message {i}: {fin}");
        let reqs = ex.run_requests.lock().unwrap().clone();
        let prompt = reqs.last().unwrap()["prompt"].as_str().unwrap();
        assert!(prompt.contains(text.trim()), "{prompt}");
        assert!(prompt.contains("台所の写真.png"), "{prompt}");
    }

    // Refused once, as every message in such a chat was: the words are the Mac's own, and the
    // chat isn't kept broken by it.
    REFUSE_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "And in oak?"})).await;
    assert_eq!(fin["state"], "error", "{fin}");
    let error = fin["error"].as_str().unwrap();
    assert!(
        error.starts_with("Claude Code couldn't start on this Mac ("),
        "{error}"
    );
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": "And in oak?"})).await;
    assert_eq!(fin["state"], "success", "{fin}");

    // Too long for a task: all of it is in the file, and the task shows the question at the end.
    let long = format!(
        "Here is my list.\n{}\nWhich of these do I buy first?",
        "- ein Regal für die Küche\n".repeat(900)
    );
    let fin = post_and_wait(d.socket.clone(), &conv, json!({"content": long})).await;
    assert_eq!(fin["state"], "success", "{fin}");
    assert_eq!(LONG_MESSAGE.lock().unwrap().take().unwrap(), long);
    let reqs = ex.run_requests.lock().unwrap().clone();
    let prompt = reqs.last().unwrap()["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("[Session context]"), "{prompt}");
    assert!(prompt.contains("/attachments/message.txt"), "{prompt}");
    assert!(prompt.contains("Here is my list."), "{prompt}");
    assert!(
        prompt.contains("Which of these do I buy first?"),
        "{prompt}"
    );

    d.stop().await;
}
