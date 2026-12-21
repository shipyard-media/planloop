//! E2E test for issue #93 on exeat-backed subscription chat turns, plus the helpers of subscription_agents.rs.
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
            hold_until_cancel: Arc::new(Mutex::new(false)),
            close_sse: broadcast::channel(8).0,
        }
    }
}

async fn health() -> Response {
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "session": "ses_sub",
        "capabilities": ["approvals", "egress.v1"],
        "egress": {"providers": []}
    }))
    .into_response()
}

async fn setup() -> Response {
    axum::Json(json!({
        "ready": true,
        "agents": [
            {"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription"},
            {"name": "codex", "description": "OpenAI Codex CLI", "available": true, "auth": "subscription"},
            {"name": "grok", "description": "Grok Build", "available": true, "auth": "none"},
            {"name": "agy", "description": "Antigravity", "available": false, "auth": "none"}
        ]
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

async fn start_run(State(st): State<MockExeat>, axum::Json(body): axum::Json<Value>) -> Response {
    st.run_requests.lock().unwrap().push(body.clone());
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
        .route("/v1/sessions/{id}/log", get(session_log))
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
    fn client(&self) -> Client {
        Client::new(self.socket.clone())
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

async fn run_turn(d_sock: PathBuf, conv: &str, content: &str) -> (String, Value) {
    let sock = d_sock.clone();
    let path = format!("/v1/conversations/{conv}/messages");
    let content = content.to_string();
    let run = tokio::task::spawn_blocking(move || {
        Client::new(sock)
            .call("POST", &path, Some(&json!({"content": content})))
            .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();
    let rp = format!("/v1/runs/{run}");
    for _ in 0..400 {
        let sock = d_sock.clone();
        let rp2 = rp.clone();
        let r =
            tokio::task::spawn_blocking(move || Client::new(sock).call("GET", &rp2, None).unwrap())
                .await
                .unwrap();
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" {
            return (run, r);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("run {run} did not finish");
}

/// Issue #93: an exeat-backed subscription chat turn that streams local file:// links
/// (split across chunks) next to a schedule directive: links and directive are removed
/// consistently from live deltas, the final content, and persisted history.
#[tokio::test]
async fn exeat_subscription_chat_strips_local_file_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    *ex.require_approval.lock().unwrap() = false;
    // SAFETY: tests in this binary that set EXEat_SOCKET use this same socket path scheme;
    // this binary runs its tests concurrently only if they do not clash, so serialize via lock.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }

    let cfg = r#"schema: 1
models:
  default: agent/claude
  aliases:
    local/qwen3: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;

    let c = d.client();
    let conv_id = tokio::task::spawn_blocking(move || {
        c.call("POST", "/v1/conversations", Some(&json!({})))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();

    let sse_events: Arc<Mutex<Vec<Value>>> = Default::default();
    let sse_events_bg = sse_events.clone();
    let sse_sock = d.socket.clone();
    let _sse_task = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut stream = tokio::net::UnixStream::connect(&sse_sock).await.unwrap();
        stream
            .write_all(
                b"GET /v1/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
            )
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            if let Some(rest) = line.strip_prefix("data: ") {
                if let Ok(v) = serde_json::from_str::<Value>(rest.trim()) {
                    sse_events_bg.lock().unwrap().push(v);
                }
            }
            line.clear();
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (run_id, fin) = run_turn(d.socket.clone(), &conv_id, "file-link-case please").await;
    assert_eq!(fin["state"], "success", "{fin}");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let prompts: Vec<String> = ex
        .run_requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r["prompt"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("Never write file:// URLs")),
        "{prompts:?}"
    );

    let events: Vec<Value> = sse_events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["conv"] == conv_id && (e["run"].as_str() == Some(run_id.as_str())))
        .cloned()
        .collect();
    let deltas: String = events
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "assistant")
        .filter_map(|e| e["delta"].as_str())
        .collect();
    for e in &events {
        if e["type"] == "message" {
            let text = format!(
                "{}{}",
                e["delta"].as_str().unwrap_or(""),
                e["content"].as_str().unwrap_or("")
            );
            assert!(
                !text.to_ascii_lowercase().contains("file://") && !text.contains("/Users/"),
                "leak in {e}"
            );
            assert!(
                !text.contains("planloop:schedule"),
                "directive leaked in {e}"
            );
        }
    }
    let contents: Vec<String> = events
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "assistant")
        .filter_map(|e| e["content"].as_str().map(str::to_string))
        .collect();
    assert_eq!(contents.len(), 1, "{events:?}");
    let content = &contents[0];
    assert!(content.contains("expenses.csv"), "{content}");
    assert!(content.contains("surfboard.md"), "{content}");
    assert!(content.contains("out.csv."), "{content}");
    assert!(content.contains("[site](https://example.com)"), "{content}");
    assert_eq!(
        deltas.trim(),
        content.trim(),
        "deltas={deltas:?} content={content:?}"
    );

    let c = d.client();
    let mp = format!("/v1/conversations/{conv_id}/messages");
    let msgs = tokio::task::spawn_blocking(move || c.call("GET", &mp, None).unwrap())
        .await
        .unwrap();
    let persisted: Vec<String> = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant" && m["kind"] != "schedule")
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(persisted, vec![content.clone()], "{msgs}");
    assert!(!msgs.to_string().contains("file:///Users"), "{msgs}");
    d.stop().await;
}
