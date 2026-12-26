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
use planloop_contract::validate_trace_replay;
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

fn assistant_replies(trace: &str) -> Vec<String> {
    trace
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "message" && e["role"] == "assistant" && e["content"].is_string())
        .map(|e| e["content"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn subscription_agent_discovery_streaming_approvals_and_errors_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_mock_exeat(&exeat_sock).await;
    // SAFETY: single test in its own integration test binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }

    let cfg = r#"schema: 1
models:
  default: local/qwen3
  aliases:
    local/qwen3: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;

    // 1. GET /v1/models surfaces signed-in subscription agents (claude, codex) and omits unsigned/unavailable ones.
    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let aliases = m["aliases"].as_array().unwrap();
    let find = |id: &str| aliases.iter().find(|a| a["alias"] == id).cloned();

    // With per-model rows, the bare `agent/claude` row appears only while it is the default.
    assert!(
        find("agent/claude").is_none(),
        "bare agent/claude only when default"
    );
    let claude =
        find("agent/claude/claude-opus-5-5").expect("agent/claude/claude-opus-5-5 surfaced");
    assert_eq!(claude["group"], "Claude Code");
    assert_eq!(claude["agent_default"], true);
    assert_eq!(claude["model"], "claude-opus-5-5");
    assert_eq!(claude["kind"], "subscription");
    assert_eq!(claude["source"], "subscription");
    assert_eq!(claude["via"], "exeat-agent");
    assert_eq!(claude["agent"], "claude");
    assert_eq!(claude["name"], "Claude Opus 5.5");
    assert_eq!(claude["provider_name"], "Claude Code");
    assert_eq!(claude["auth"], "subscription");
    assert_eq!(claude["available"], true);

    let codex = find("agent/codex/gpt-6.2-astra").expect("agent/codex/gpt-6.2-astra surfaced");
    assert_eq!(codex["kind"], "subscription");
    assert_eq!(codex["provider_name"], "Codex");
    assert_eq!(codex["group"], "Codex");
    let local = find("local/qwen3").expect("local present");
    assert_eq!(local["group"], "On This Mac");
    assert_eq!(local["provider_name"], "On This Mac");
    assert!(
        aliases.iter().all(|a| a["group"].is_string()),
        "{aliases:?}"
    );

    // Signed-out grok and agy are listed only as unavailable rows that ask for a sign-in
    // (planloop#127), never as models to pick.
    for agent in ["grok", "agy"] {
        let row = find(&format!("agent/{agent}")).expect("signed-out agent listed");
        assert_eq!(row["available"], false, "{row}");
        assert_eq!(row["needs"], "sign_in", "{row}");
        assert!(
            aliases
                .iter()
                .filter(|a| a["agent"] == agent)
                .all(|a| a["available"] == false),
            "{agent} not offered as ready"
        );
    }
    let ready: Vec<_> = m["subscription_agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["available"] == true)
        .collect();
    assert_eq!(ready.len(), 2);

    // A saved default whose subscription isn't signed in gives the same reason and the same
    // fix as the agent's own row (planloop#136).
    std::fs::write(
        root.join("config.yaml"),
        cfg.replace("default: local/qwen3", "default: agent/grok/grok-build"),
    )
    .unwrap();
    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let rows = m["aliases"].as_array().unwrap();
    let saved = rows
        .iter()
        .find(|a| a["alias"] == "agent/grok/grok-build")
        .expect("the saved default is listed");
    let own = rows.iter().find(|a| a["alias"] == "agent/grok").unwrap();
    assert_eq!(saved["available"], false, "{saved}");
    assert_eq!(saved["why"], own["why"], "{saved}");
    assert_eq!(saved["needs"], "sign_in", "{saved}");
    std::fs::write(root.join("config.yaml"), cfg).unwrap();

    // 2. Setting default model to agent/claude succeeds; setting to unsigned agent/grok fails.
    let c = d.client();
    let set_def = tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            "/v1/models/default",
            Some(&json!({"alias": "agent/claude"})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(set_def["default"], "agent/claude");
    // Saved as default, the bare `agent/claude` row is listed again.
    let c = d.client();
    let m2 = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let bare = m2["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "agent/claude")
        .cloned()
        .expect("bare agent/claude listed while it is the default");
    assert_eq!(bare["default"], true);
    assert_eq!(bare["provider_name"], "Claude Code");

    let c = d.client();
    let bad = tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            "/v1/models/default",
            Some(&json!({"alias": "agent/grok"})),
        )
    })
    .await
    .unwrap();
    assert!(bad.is_err());

    // 3. Run a conversation turn through agent/claude with approval bridging + streaming output.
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

    // Subscribe to planloopd's live GET /v1/events SSE stream BEFORE starting the turn!
    let sse_events: Arc<Mutex<Vec<Value>>> = Default::default();
    let sse_events_bg = sse_events.clone();
    let sse_sock = d.socket.clone();
    let sse_task = tokio::spawn(async move {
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

    let c = d.client();
    let msg_path = format!("/v1/conversations/{conv_id}/messages");
    let run_id = tokio::task::spawn_blocking(move || {
        c.call("POST", &msg_path, Some(&json!({"content": "Ship the PR"})))
            .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    let c = d.client();
    tokio::task::spawn_blocking(move || {
        c.call(
            "POST",
            "/v1/approvals/ap_deadbeef/approve",
            Some(&json!({})),
        )
        .unwrap()
    })
    .await
    .unwrap();

    let run_path = format!("/v1/runs/{run_id}");
    let mut final_run = Value::Null;
    for _ in 0..100 {
        let sock = d.socket.clone();
        let rp = run_path.clone();
        let r =
            tokio::task::spawn_blocking(move || Client::new(sock).call("GET", &rp, None).unwrap())
                .await
                .unwrap();
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" {
            final_run = r;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(final_run["state"], "success", "{final_run}");
    assert_eq!(final_run["alias"], "agent/claude");
    assert_eq!(ex.approved_ids.lock().unwrap().as_slice(), ["ap_deadbeef"]);
    {
        let reqs = ex.run_requests.lock().unwrap();
        assert_eq!(reqs[0]["agent"], "claude");
        // The CLI runs in the conversation's own folder, never in sessions/ (#104).
        assert_eq!(
            reqs[0]["project"],
            root.join("workspaces").join(&conv_id).display().to_string(),
            "{}",
            reqs[0]
        );
        assert!(
            reqs[0]["prompt"]
                .as_str()
                .unwrap()
                .contains("This turn is read-only."),
            "{}",
            reqs[0]
        );
        assert_eq!(
            reqs[0]["command"],
            serde_json::json!([
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--no-session-persistence",
                "--disallowedTools",
                "Bash,Edit,Write,NotebookEdit",
                "--allowedTools",
                "WebSearch"
            ]),
            "main-chat agent/claude turn must deny writing tools (exeat appends acceptEdits): {}",
            reqs[0]
        );
    }

    let trace_path = root.join("sessions").join(&conv_id).join("trace.jsonl");
    let trace_text = std::fs::read_to_string(&trace_path).unwrap();
    let trace_events: Vec<Value> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        validate_trace_replay(&trace_text).is_empty(),
        "trace replay conforms to contract"
    );
    assert!(trace_events
        .iter()
        .any(|e| e["type"] == "approval.requested" && e["approval"] == "ap_deadbeef"));
    assert!(trace_events.iter().any(|e| e["type"] == "approval.resolved"
        && e["approval"] == "ap_deadbeef"
        && e["state"] == "approved"));
    let reply = trace_events
        .iter()
        .find(|e| e["type"] == "message" && e["role"] == "assistant")
        .expect("assistant message in trace");
    let reply_text = reply["content"].as_str().unwrap();
    assert!(reply_text.starts_with("Hello from "), "{reply_text:?}");
    assert!(reply_text.contains("[redacted]"), "{reply_text:?}");
    assert!(
        reply_text.ends_with("claude subscription!"),
        "{reply_text:?}"
    );
    assert!(!reply_text.contains("sk-ant"), "{reply_text:?}");
    assert!(
        !reply_text.contains("FOREIGN_SANDBOX_LEAK"),
        "{reply_text:?}"
    );
    assert!(
        !reply_text.contains("UNSCOPED_EVENT_LEAK"),
        "{reply_text:?}"
    );
    assert!(
        !reply_text.contains("SHOULD_NOT_OVERRIDE_STREAMED_REPLY"),
        "{reply_text:?}"
    );

    // 4. Per-conversation override to agent/codex + error handling (non-zero exit + unanswered approval cleanup).
    let c = d.client();
    let model_path = format!("/v1/conversations/{conv_id}/model");
    tokio::task::spawn_blocking(move || {
        c.call("PUT", &model_path, Some(&json!({"alias": "agent/codex"})))
            .unwrap()
    })
    .await
    .unwrap();

    *ex.require_approval.lock().unwrap() = false;
    *ex.next_exit_code.lock().unwrap() = 1;
    let c = d.client();
    let msg_path = format!("/v1/conversations/{conv_id}/messages");
    let run2_id = tokio::task::spawn_blocking(move || {
        c.call(
            "POST",
            &msg_path,
            Some(&json!({"content": "Do risky thing"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();

    let run2_path = format!("/v1/runs/{run2_id}");
    let mut final_run2 = Value::Null;
    for _ in 0..100 {
        let sock = d.socket.clone();
        let rp = run2_path.clone();
        let r =
            tokio::task::spawn_blocking(move || Client::new(sock).call("GET", &rp, None).unwrap())
                .await
                .unwrap();
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" {
            final_run2 = r;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(final_run2["state"], "error", "{final_run2}");
    assert_eq!(final_run2["alias"], "agent/codex");
    assert!(
        final_run2["error"]
            .as_str()
            .unwrap_or("")
            .contains("exited with code 1"),
        "{final_run2}"
    );
    let trace_text2 = std::fs::read_to_string(&trace_path).unwrap();
    let trace_events2: Vec<Value> = trace_text2
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        validate_trace_replay(&trace_text2).is_empty(),
        "trace replay still conforms after error"
    );
    assert!(trace_events2
        .iter()
        .any(|e| e["type"] == "approval.resolved" && e["approval"] == "ap_cafe1234"));

    // Verify live SSE deltas arrived BEFORE the run finished, with zero secret or foreign-sandbox leaks.
    {
        let evs = sse_events.lock().unwrap();
        let run1_deltas: Vec<&str> = evs
            .iter()
            .filter(|e| e["run"] == run_id && e["type"] == "message" && e["delta"].is_string())
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert!(!run1_deltas.is_empty(), "expected live SSE deltas: {evs:?}");
        let combined = run1_deltas.join("");
        assert!(
            !combined.contains("sk-ant"),
            "live SSE leaked secret: {combined:?}"
        );
        assert!(
            !combined.contains("\u{1b}"),
            "live SSE leaked ANSI: {combined:?}"
        );
        assert!(!combined.contains("FOREIGN_SANDBOX_LEAK"), "{combined:?}");
        assert!(!combined.contains("UNSCOPED_EVENT_LEAK"), "{combined:?}");
        // At least one delta must have been emitted BEFORE the final assistant message event.
        let first_delta_pos = evs
            .iter()
            .position(|e| e["run"] == run_id && e["type"] == "message" && e["delta"].is_string())
            .unwrap();
        let final_msg_pos = evs
            .iter()
            .position(|e| {
                e["run"] == run_id
                    && e["type"] == "message"
                    && e["role"] == "assistant"
                    && e["content"].is_string()
            })
            .unwrap();
        assert!(
            first_delta_pos < final_msg_pos,
            "delta must arrive before completion"
        );
    }

    // 5. Cancellation: even when exeat's /stop takes 600ms, open approval is revoked IMMEDIATELY
    //    and late pending approvals sent during stopping are ignored.
    *ex.hold_until_cancel.lock().unwrap() = true;
    *ex.stop_delay_ms.lock().unwrap() = 600;
    *ex.require_approval.lock().unwrap() = false;
    let c = d.client();
    let msg_path = format!("/v1/conversations/{conv_id}/messages");
    let run3_id = tokio::task::spawn_blocking(move || {
        c.call("POST", &msg_path, Some(&json!({"content": "Long task"})))
            .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();

    // Wait for ap_beef0001 to be requested in trace.
    for _ in 0..50 {
        let t = std::fs::read_to_string(&trace_path).unwrap();
        if t.contains("ap_beef0001") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cancel_started = std::time::Instant::now();
    let c = d.client();
    let cancel_path = format!("/v1/runs/{run3_id}/cancel");
    tokio::task::spawn_blocking(move || c.call("POST", &cancel_path, Some(&json!({}))).unwrap())
        .await
        .unwrap();

    // Open approval ap_beef0001 must be resolved IMMEDIATELY (< 350ms, well before the 600ms /stop delay!).
    let mut resolved_fast = false;
    for _ in 0..35 {
        let t = std::fs::read_to_string(&trace_path).unwrap();
        let has_resolved = t.lines().any(|l| {
            serde_json::from_str::<Value>(l)
                .is_ok_and(|e| e["type"] == "approval.resolved" && e["approval"] == "ap_beef0001")
        });
        if has_resolved {
            resolved_fast = cancel_started.elapsed() < Duration::from_millis(400);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        resolved_fast,
        "approval must be revoked immediately on cancel without waiting for /stop"
    );

    let run3_path = format!("/v1/runs/{run3_id}");
    let mut final_run3 = Value::Null;
    for _ in 0..100 {
        let sock = d.socket.clone();
        let rp = run3_path.clone();
        let r =
            tokio::task::spawn_blocking(move || Client::new(sock).call("GET", &rp, None).unwrap())
                .await
                .unwrap();
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" && st != "cancelling" {
            final_run3 = r;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(final_run3["state"], "cancelled", "{final_run3}");
    let trace_final = std::fs::read_to_string(&trace_path).unwrap();
    assert!(
        validate_trace_replay(&trace_final).is_empty(),
        "trace replay conforms after cancel"
    );
    assert!(
        !trace_final.contains("ap_beef0002"),
        "late approval during stopping must be ignored"
    );

    *ex.hold_until_cancel.lock().unwrap() = false;
    *ex.require_approval.lock().unwrap() = false;
    *ex.next_exit_code.lock().unwrap() = 0;
    // 6. SSE delivers chunk 1 and then closes; the rest of the reply is only in the log.
    let (drop_run, drop_final) = run_turn(d.socket.clone(), &conv_id, "drop-sse-case").await;
    assert_eq!(drop_final["state"], "success", "{drop_final}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let trace_drop = std::fs::read_to_string(&trace_path).unwrap();
    let replies = assistant_replies(&trace_drop);
    let drop_reply = replies.last().unwrap();
    assert_eq!(
        drop_reply, "first chunk second part third part",
        "{drop_reply:?}"
    );
    {
        let evs = sse_events.lock().unwrap();
        let live: String = evs
            .iter()
            .filter(|e| {
                e["run"] == drop_run.as_str() && e["type"] == "message" && e["delta"].is_string()
            })
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(
            live, "first chunk second part third part",
            "live stream: {live:?}"
        );
    }

    // 7. A multi-line PEM private key split across SSE chunks, including a chunk that ends
    //    mid-"-----END", never leaks key body bytes live or in the saved reply.
    let (pem_run, pem_final) = run_turn(d.socket.clone(), &conv_id, "pem-case").await;
    assert_eq!(pem_final["state"], "success", "{pem_final}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let trace_pem = std::fs::read_to_string(&trace_path).unwrap();
    let replies = assistant_replies(&trace_pem);
    let pem_reply = replies.last().unwrap();
    assert_eq!(
        pem_reply, "here is the key:\n[redacted]\nafter the key done",
        "{pem_reply:?}"
    );
    {
        let evs = sse_events.lock().unwrap();
        let live: String = evs
            .iter()
            .filter(|e| {
                e["run"] == pem_run.as_str() && e["type"] == "message" && e["delta"].is_string()
            })
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert!(!live.is_empty(), "expected live deltas for the PEM run");
        for frag in [
            "AAAABBBB",
            "EEEEFFFF",
            "IIIIJJJJ",
            "PRIVATE KEY",
            "BEGIN RSA",
            "END RSA",
        ] {
            assert!(!live.contains(frag), "live stream leaked {frag}: {live:?}");
            assert!(!trace_pem.contains(frag), "saved trace leaked {frag}");
        }
        assert!(live.contains("[redacted]"), "{live:?}");
    }

    sse_task.abort();
    d.stop().await;
}
