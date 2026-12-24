//! Integration tests for `#103`: sub-50ms fast message submit, `client_message_id`
//! idempotency, mid-run steering/stop/interrupts across direct tool loops, coding workflows,
//! and subscription CLI containers, race promotion, one-shot `POST /v1/conversations`, and
//! secret redaction.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, oneshot, Notify};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ExeatEnvGuard(Option<std::ffi::OsString>);

impl ExeatEnvGuard {
    fn set(sock: &Path) -> Self {
        let prev = std::env::var_os("EXEAT_SOCKET");
        std::env::set_var("EXEAT_SOCKET", sock);
        Self(prev)
    }
}

impl Drop for ExeatEnvGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("EXEAT_SOCKET", v),
            None => std::env::remove_var("EXEAT_SOCKET"),
        }
    }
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

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

async fn wait_run(d: &Daemon, run: &str) -> Value {
    let c = d.client();
    let rid = run.to_string();
    blocking(move || {
        let mut last = Value::Null;
        for _ in 0..600 {
            let r = c.call("GET", &format!("/v1/runs/{rid}"), None).unwrap();
            let st = r["state"].as_str().unwrap_or("");
            if !matches!(st, "running" | "queued" | "cancelling") {
                return r;
            }
            last = r;
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("run {rid} did not finish; last={last:?}");
    })
    .await
}

fn validate_trace(root: &Path, conv: &str) -> Vec<Value> {
    let path = root.join("sessions").join(conv).join("trace.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let errs = validate_trace_replay(&text);
    assert!(errs.is_empty(), "trace replay failed: {errs:?}\n{text}");
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 0 }\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

// ---------- Scriptable Mock OpenAI-Compatible Model Server ----------

#[derive(Clone)]
enum MockReply {
    Text(String),
    ToolCalls(Vec<(String, Value)>),
    SlowChunks {
        chunks: Vec<String>,
        delay_ms: u64,
        first_chunk_sent: Arc<Notify>,
        gate: Option<Arc<Notify>>,
    },
    Hold {
        reply: String,
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
}

#[derive(Clone, Default)]
struct MockModelState {
    script: Arc<Mutex<VecDeque<MockReply>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

struct MockModel {
    base_url: String,
    state: MockModelState,
}

impl MockModel {
    async fn start() -> Self {
        let state = MockModelState::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(mock_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
            state,
        }
    }

    fn push(&self, reply: MockReply) {
        self.state.script.lock().unwrap().push_back(reply);
    }

    fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }
}

async fn mock_chat(State(st): State<MockModelState>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap();
    st.requests.lock().unwrap().push(v);
    let next = st
        .script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| MockReply::Text("ok".to_string()));

    let sse_stream = |chunks: Vec<Value>| {
        let mut items: Vec<Result<Bytes, Infallible>> = chunks
            .into_iter()
            .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
            .collect();
        items.push(Ok(Bytes::from("data: [DONE]\n\n")));
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(items)))
            .unwrap()
    };

    match next {
        MockReply::Text(s) => sse_stream(vec![
            json!({"choices":[{"index":0,"delta":{"content":s},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ]),
        MockReply::ToolCalls(calls) => {
            let mut chunks = Vec::new();
            for (idx, (name, args)) in calls.into_iter().enumerate() {
                chunks.push(json!({
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "id": format!("call_{idx}"),
                                "type": "function",
                                "function": {"name": name, "arguments": args.to_string()}
                            }]
                        },
                        "finish_reason": null
                    }]
                }));
            }
            chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}));
            sse_stream(chunks)
        }
        MockReply::SlowChunks {
            chunks,
            delay_ms,
            first_chunk_sent,
            gate,
        } => {
            let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
            tokio::spawn(async move {
                for (i, ch) in chunks.into_iter().enumerate() {
                    let line = json!({"choices":[{"index":0,"delta":{"content":ch},"finish_reason":null}]});
                    if tx
                        .send(Ok(Bytes::from(format!("data: {line}\n\n"))))
                        .is_err()
                    {
                        return;
                    }
                    if i == 0 {
                        first_chunk_sent.notify_one();
                        if let Some(ref g) = gate {
                            g.notified().await;
                        }
                    }
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
                let stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                let _ = tx.send(Ok(Bytes::from(format!("data: {stop}\n\n"))));
                let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n")));
            });
            let stream = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }
        MockReply::Hold {
            reply,
            started,
            release,
        } => {
            started.notify_one();
            release.notified().await;
            sse_stream(vec![
                json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            ])
        }
    }
}

// ---------- Mock Exeat Unix Socket (supports slow probes & subscription CLI sessions) ----------

#[derive(Clone)]
struct MockExeatState {
    probe_delay_ms: Arc<AtomicU64>,
    health_status: Arc<Mutex<u16>>,
    agents: Arc<Mutex<Vec<String>>>,
    egress_providers: Arc<Mutex<Vec<String>>>,
    sessions: Arc<Mutex<Vec<Value>>>,
    run_requests: Arc<Mutex<Vec<Value>>>,
    stops: Arc<Mutex<Vec<String>>>,
    sub_replies: Arc<Mutex<VecDeque<(String, bool)>>>, // (reply, wait_for_stop)
    session_started: Arc<Notify>,
    events_tx: broadcast::Sender<Value>,
}

async fn start_mock_exeat(sock: &Path, probe_delay_ms: u64) -> MockExeatState {
    let (events_tx, _) = broadcast::channel(64);
    let st = MockExeatState {
        probe_delay_ms: Arc::new(AtomicU64::new(probe_delay_ms)),
        health_status: Arc::new(Mutex::new(200)),
        agents: Arc::new(Mutex::new(vec!["claude".to_string()])),
        egress_providers: Arc::new(Mutex::new(Vec::new())),
        sessions: Arc::new(Mutex::new(Vec::new())),
        run_requests: Arc::new(Mutex::new(Vec::new())),
        stops: Arc::new(Mutex::new(Vec::new())),
        sub_replies: Arc::new(Mutex::new(VecDeque::new())),
        session_started: Arc::new(Notify::new()),
        events_tx,
    };

    let app = Router::new()
        .route("/v1/health", get(ex_health))
        .route("/v1/setup", get(ex_setup))
        .route("/v1/addons", get(ex_addons))
        .route("/v1/events", get(ex_events))
        .route("/v1/sessions", get(ex_sessions).post(ex_post_session))
        .route("/v1/sessions/{id}/stop", post(ex_stop_session))
        .route("/v1/sessions/{id}/log", get(ex_session_log))
        .route("/v1/egress/{provider}/v1/models", get(ex_egress_models))
        .with_state(st.clone());

    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    st
}

async fn maybe_delay(st: &MockExeatState) {
    let ms = st.probe_delay_ms.load(Ordering::SeqCst);
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

async fn ex_health(State(st): State<MockExeatState>) -> Response {
    maybe_delay(&st).await;
    let code = *st.health_status.lock().unwrap();
    if code != 200 {
        return (
            StatusCode::from_u16(code).unwrap(),
            Json(json!({"error": "exeat health failed"})),
        )
            .into_response();
    }
    let providers = st.egress_providers.lock().unwrap().clone();
    let mut caps = vec!["mcp_bridge".to_string()];
    if !providers.is_empty() {
        caps.push("egress.v1".to_string());
    }
    Json(json!({
        "ok": true,
        "capabilities": caps,
        "egress": {"providers": providers}
    }))
    .into_response()
}

async fn ex_setup(State(st): State<MockExeatState>) -> Response {
    maybe_delay(&st).await;
    let agents = st.agents.lock().unwrap().clone();
    let rows: Vec<Value> = agents
        .into_iter()
        .map(|a| {
            json!({
                "name": a,
                "available": true,
                "signed_in": true,
                "subscription_signed_in": true,
            })
        })
        .collect();
    Json(json!({"agents": rows, "mcp_bridge": true})).into_response()
}

async fn ex_addons(State(st): State<MockExeatState>) -> Response {
    maybe_delay(&st).await;
    let agents = st.agents.lock().unwrap().clone();
    let rows: Vec<Value> = agents
        .into_iter()
        .map(|a| json!({"name": a, "installed": true, "signed_in": true}))
        .collect();
    Json(json!({"agents": rows})).into_response()
}

async fn ex_egress_models(State(st): State<MockExeatState>) -> Response {
    maybe_delay(&st).await;
    Json(json!({"data": [{"id": "model-a"}]})).into_response()
}

async fn ex_events(
    State(st): State<MockExeatState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = st.events_tx.subscribe();
    let s = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(v) => return Some((Ok(Event::default().data(v.to_string())), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(s).keep_alive(KeepAlive::default())
}

async fn ex_sessions(State(st): State<MockExeatState>) -> Json<Value> {
    let list = st.sessions.lock().unwrap().clone();
    Json(json!({"sessions": list}))
}

async fn ex_post_session(State(st): State<MockExeatState>, Json(body): Json<Value>) -> Json<Value> {
    let n = st.run_requests.lock().unwrap().len() + 1;
    let sbx = format!("sbx_m{n:04}");
    st.run_requests.lock().unwrap().push(body);
    let (reply, hold) = st
        .sub_replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(("CLI reply.".to_string(), false));
    st.sessions.lock().unwrap().push(json!({
        "id": sbx,
        "status": "running",
        "exit_code": Value::Null,
        "last_line": reply,
        "log": reply,
    }));
    st.session_started.notify_one();

    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        if !hold {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = st2.events_tx.send(json!({
                "type": "output",
                "sandbox": sbx2,
                "delta": reply,
            }));
            let mut list = st2.sessions.lock().unwrap();
            if let Some(s) = list.iter_mut().find(|s| s["id"] == sbx2) {
                s["status"] = json!("exited");
                s["exit_code"] = json!(0);
            }
        }
    });
    Json(json!({"id": sbx}))
}

async fn ex_stop_session(
    State(st): State<MockExeatState>,
    AxPath(id): AxPath<String>,
) -> Json<Value> {
    st.stops.lock().unwrap().push(id.clone());
    let mut list = st.sessions.lock().unwrap();
    if let Some(s) = list.iter_mut().find(|s| s["id"] == id) {
        s["status"] = json!("exited");
        s["exit_code"] = json!(143);
    }
    Json(json!({"stopped": true}))
}

async fn ex_session_log(
    State(st): State<MockExeatState>,
    AxPath(id): AxPath<String>,
) -> Json<Value> {
    let list = st.sessions.lock().unwrap();
    let text = list
        .iter()
        .find(|s| s["id"] == id)
        .and_then(|s| s["log"].as_str())
        .unwrap_or("");
    Json(json!({"tail": text, "truncated": false}))
}

// ---------- Tests ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_submit_under_50ms_with_slow_exeat_and_large_attachment() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    // Slow mock exeat sleeping 1,800ms on /v1/health, /v1/setup, /v1/addons, /v1/egress/*/models.
    let ex_sock = tmp.path().join("slow-exeat.sock");
    let _ex = start_mock_exeat(&ex_sock, 1800).await;
    let _guard = ExeatEnvGuard::set(&ex_sock);

    let model = MockModel::start().await;
    model.push(MockReply::Text("Handled large attachment.".into()));
    model.push(MockReply::Text("Auto workflow checked.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
exeat:
  projects: ["{}"]
"#,
        model.base_url,
        proj.display()
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    // Upload a 5 MB binary attachment first.
    let large_payload = vec![0x42u8; 5 * 1024 * 1024];
    let att_id = {
        let sock = d.socket.clone();
        let cv = conv.clone();
        blocking(move || {
            use std::io::{Read, Write};
            let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            let head = format!(
                "POST /v1/conversations/{cv}/attachments?name=big.bin HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                large_payload.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            s.write_all(&large_payload).unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            let (_, body) = buf.split_once("\r\n\r\n").unwrap();
            let v: Value = serde_json::from_str(body).unwrap();
            v["id"].as_str().unwrap().to_string()
        })
        .await
    };

    // 1. Plain chat submit with 5 MB attachment while exeat sleeps 1.8s MUST return < 50ms.
    let (status, body, elapsed) = blocking({
        let c = d.client();
        let cv = conv.clone();
        let aid = att_id.clone();
        move || {
            let t0 = Instant::now();
            let (st, v) = c
                .request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({
                        "content": "Summarize this file",
                        "attachments": [aid],
                        "workflow": "chat"
                    })),
                )
                .unwrap();
            (st, v, t0.elapsed())
        }
    })
    .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["disposition"], "started", "{body}");
    assert!(
        elapsed < Duration::from_millis(50),
        "submit took {:?} (must be < 50ms even with 5MB attachment & 1.8s slow exeat)",
        elapsed
    );
    let r1 = wait_run(&d, body["run"].as_str().unwrap()).await;
    assert_eq!(r1["state"], "success", "{r1}");
    // Verify the 5 MB file was copied asynchronously into .kip/uploads/.
    assert_eq!(
        std::fs::metadata(
            root.join("workspaces")
                .join(&conv)
                .join(".kip/uploads/big.bin")
        )
        .unwrap()
        .len(),
        5 * 1024 * 1024
    );

    // 2. Coding-looking prompt in workflow: "auto" while exeat sleeps 1.8s MUST ALSO return < 50ms.
    let (status2, body2, elapsed2) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            let t0 = Instant::now();
            let (st, v) = c
                .request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "Implement foo() in src/lib.rs"})),
                )
                .unwrap();
            (st, v, t0.elapsed())
        }
    })
    .await;
    assert_eq!(status2, 202, "{body2}");
    assert!(
        elapsed2 < Duration::from_millis(50),
        "auto workflow submit took {:?} (must be < 50ms)",
        elapsed2
    );
    let _ = wait_run(&d, body2["run"].as_str().unwrap()).await;

    // 3. Explicit workflow: "code" when slow exeat returns 500 still returns 202 <50ms,
    //    transitions run to error asynchronously, and drains queued follow-ups!
    *_ex.health_status.lock().unwrap() = 500;
    _ex.probe_delay_ms.store(1200, Ordering::SeqCst);
    model.push(MockReply::Text("After async error.".into()));
    let (status3, body3, elapsed3) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            let t0 = Instant::now();
            let (st, v) = c
                .request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "Fix src/lib.rs", "workflow": "code"})),
                )
                .unwrap();
            (st, v, t0.elapsed())
        }
    })
    .await;
    // Wait: if ExeatProbeCache is still warm from startup (within 15s TTL), it returns 202 -> runs async
    // or if health_status=500 wasn't cached yet, it returns 202 and fails asynchronously!
    // Either way, latency MUST be < 50ms.
    assert!(
        elapsed3 < Duration::from_millis(50),
        "code submit took {:?} (must be < 50ms)",
        elapsed3
    );
    if status3 == 202 {
        let run3 = body3["run"].as_str().unwrap().to_string();
        // Queue a chat message behind it to verify drain_next unblocks on async setup error.
        let (st_q, b_q) = blocking({
            let c = d.client();
            let cv = conv.clone();
            move || {
                c.request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "Say ok", "workflow": "chat", "mode": "queue"})),
                )
                .unwrap()
            }
        })
        .await;
        assert_eq!(st_q, 202, "{b_q}");
        let r3 = wait_run(&d, &run3).await;
        assert_eq!(r3["state"], "error", "{r3}");
        let r_q = wait_run(&d, b_q["run"].as_str().unwrap()).await;
        assert_eq!(r_q["state"], "success", "{r_q}");
    }

    validate_trace(&root, &conv);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_message_id_idempotency_conflict_and_restart_survival() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let model = MockModel::start().await;
    model.push(MockReply::Text("First reply.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    // Upload an attachment to verify retry does NOT 409 on claimed attachment.
    let att_id = {
        let sock = d.socket.clone();
        let cv = conv.clone();
        blocking(move || {
            use std::io::{Read, Write};
            let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            let payload = b"hello attachment";
            let head = format!(
                "POST /v1/conversations/{cv}/attachments?name=note.txt HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            s.write_all(payload).unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            let (_, body) = buf.split_once("\r\n\r\n").unwrap();
            serde_json::from_str::<Value>(body).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .await
    };

    let cid = "msg-idem-001";
    let payload = json!({
        "content": "Read note.txt",
        "attachments": [att_id],
        "client_message_id": cid,
    });
    let (st1, rec1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        let p = payload.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&p),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st1, 202, "{rec1}");
    assert_eq!(rec1["client_message_id"], cid);
    assert_eq!(rec1["disposition"], "started");

    // Exact retry immediately returns identical 202 receipt (no duplicate run, no 409 on attachment).
    let (st2, rec2) = blocking({
        let c = d.client();
        let cv = conv.clone();
        let p = payload.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&p),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st2, 202, "{rec2}");
    assert_eq!(rec2, rec1);

    // Conflicting reuse returns 409 with code: client_message_id_conflict.
    let (st_conflict, err_conflict) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Different content", "client_message_id": cid})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_conflict, 409, "{err_conflict}");
    assert_eq!(err_conflict["code"], "client_message_id_conflict");

    // Invalid client_message_id -> 400.
    let (st_bad, _) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "hi", "client_message_id": "has space"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_bad, 400);

    let r1 = wait_run(&d, rec1["run"].as_str().unwrap()).await;
    assert_eq!(r1["state"], "success", "{r1}");
    assert_eq!(model.requests().len(), 1);

    // Restart daemon (Engine reopen) and verify idempotency + conflict survive!
    d.stop().await;
    let d2 = Daemon::start(&root).await;

    let (st3, rec3) = blocking({
        let c = d2.client();
        let cv = conv.clone();
        let p = payload.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&p),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st3, 202, "{rec3}");
    assert_eq!(rec3["run"], rec1["run"]);
    assert_eq!(rec3["client_message_id"], cid);
    assert_eq!(rec3["disposition"], "started");

    let (st_conflict2, err_conflict2) = blocking({
        let c = d2.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Mutated after restart", "client_message_id": cid})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_conflict2, 409, "{err_conflict2}");
    assert_eq!(err_conflict2["code"], "client_message_id_conflict");

    assert_eq!(model.requests().len(), 1);
    validate_trace(&root, &conv);
    d2.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_tool_loop_mid_run_steer_skips_batch_and_redacts_secrets() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let started_flag = tmp.path().join("slow_tool_started");
    let release_flag = tmp.path().join("slow_tool_release");
    let mcp_sh = tmp.path().join("mcp.sh");
    std::fs::write(
        &mcp_sh,
        format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *"\"method\":\"initialize\""*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"demo","version":"1.0"}}}}}}\n' "$id"
      ;;
    *"\"method\":\"tools/list\""*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"slow","description":"slow tool","inputSchema":{{"type":"object","properties":{{}}}}}},{{"name":"second","description":"second tool","inputSchema":{{"type":"object","properties":{{}}}}}}]}}}}\n' "$id"
      ;;
    *"\"name\":\"slow\""*)
      touch "{}"
      while [ ! -f "{}" ]; do sleep 0.02; done
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"slow done"}}]}}}}\n' "$id"
      ;;
    *"\"name\":\"second\""*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"second should be skipped"}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
            started_flag.display(),
            release_flag.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mcp_sh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let model = MockModel::start().await;
    // Call 1: requests two tools in one batch (`demo__slow` + `demo__second`).
    model.push(MockReply::ToolCalls(vec![
        ("demo__slow".into(), json!({})),
        ("demo__second".into(), json!({})),
    ]));
    // Call 2 (after steer): replies finally.
    model.push(MockReply::Text("Steered reply.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
tools:
  plan_steps: false
  mcp_servers:
    demo: {{ command: "{}", trust: host }}
conversations:
  auto_title: false
"#,
        model.base_url,
        mcp_sh.display()
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    // Collect SSE events.
    let sse_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (sub_tx, sub_rx) = std::sync::mpsc::channel();
    let sse_out = sse_events.clone();
    let c_sse = d.client();
    let cv_sse = conv.clone();
    std::thread::spawn(move || {
        let events = c_sse.events(&format!("conv={cv_sse}")).unwrap();
        sub_tx.send(()).unwrap();
        for ev in events {
            let Ok(v) = ev else { break };
            sse_out.lock().unwrap().push(v);
        }
    });
    sub_rx.recv().unwrap();

    let (st1, body1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Run demo tools", "client_message_id": "m-1"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st1, 202);
    let run1 = body1["run"].as_str().unwrap().to_string();

    // Wait until `demo__slow` is executing.
    for _ in 0..200 {
        if started_flag.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started_flag.exists(), "slow tool never started");

    // Send mid-run steer containing a secret token!
    let fake_key = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ123456";
    let (st_steer, body_steer) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({
                    "content": format!("Wait, use key {fake_key} instead"),
                    "mode": "steer",
                    "client_message_id": "m-steer-1",
                })),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_steer, 202, "{body_steer}");
    assert_eq!(body_steer["disposition"], "steered", "{body_steer}");
    assert_eq!(body_steer["run"], run1);
    assert_eq!(body_steer["target_run"], run1);
    assert!(body_steer["steer_id"].as_str().is_some());

    // Release slow tool; `demo__second` must be skipped via Checkpoint 2.
    std::fs::write(&release_flag, b"go").unwrap();
    let fin = tokio::time::timeout(Duration::from_secs(8), wait_run(&d, &run1))
        .await
        .unwrap_or_else(|_| {
            let tr = std::fs::read_to_string(root.join("sessions").join(&conv).join("trace.jsonl"))
                .unwrap_or_default();
            panic!("wait_run(&run1) timed out; trace=\n{tr}");
        });
    assert_eq!(fin["state"], "success", "{fin}");

    // Verify model call 2 received synthetic skip result + steered user message with valid role alternation.
    let reqs = model.requests();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    let msgs2 = reqs[1]["messages"].as_array().unwrap();
    let tool_results: Vec<&Value> = msgs2.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_results.len(), 2, "{msgs2:?}");
    assert_eq!(tool_results[0]["content"], "slow done");
    assert!(tool_results[1]["content"]
        .as_str()
        .unwrap()
        .contains("Skipped: the user sent new instructions mid-turn."));
    assert!(
        msgs2.last().unwrap()["role"] == "user"
            && msgs2.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("Wait, use key")
    );
    // Secret must never appear in trace or SSE!
    let trace_raw =
        std::fs::read_to_string(root.join("sessions").join(&conv).join("trace.jsonl")).unwrap();
    assert!(
        !trace_raw.contains("ABCDEFGH"),
        "secret leaked in trace: {trace_raw}"
    );

    let evs = validate_trace(&root, &conv);
    assert!(evs.iter().any(|e| e["type"] == "steer.accepted"));
    assert!(evs
        .iter()
        .any(|e| e["type"] == "steer.applied" && e["at"] == "after_tools"));

    let sse = sse_events.lock().unwrap().clone();
    assert!(sse.iter().any(|e| e["type"] == "message"
        && e["role"] == "user"
        && e["client_message_id"] == "m-steer-1"
        && e["steered"] == true));
    assert!(sse.iter().any(|e| e["type"] == "steer.accepted"));
    assert!(sse
        .iter()
        .any(|e| e["type"] == "steer.applied" && e["at"] == "after_tools"));
    assert!(
        !serde_json::to_string(&sse).unwrap().contains("ABCDEFGH"),
        "secret leaked on SSE"
    );

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_tool_loop_late_steer_during_final_reply_triggers_before_final() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let first_chunk = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());

    let model = MockModel::start().await;
    model.push(MockReply::SlowChunks {
        chunks: vec!["First ".into(), "answer.".into()],
        delay_ms: 10,
        first_chunk_sent: first_chunk.clone(),
        gate: Some(gate.clone()),
    });
    model.push(MockReply::Text("Updated final answer.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    let (st1, body1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Hello"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st1, 202);
    let run1 = body1["run"].as_str().unwrap().to_string();

    first_chunk.notified().await;

    let (st2, body2) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "also keep it concise", "mode": "steer"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st2, 202);
    assert_eq!(body2["disposition"], "steered");

    gate.notify_one();
    let fin = tokio::time::timeout(Duration::from_secs(8), wait_run(&d, &run1))
        .await
        .unwrap_or_else(|_| {
            let tr = std::fs::read_to_string(root.join("sessions").join(&conv).join("trace.jsonl"))
                .unwrap_or_default();
            panic!("wait_run(&run1) timed out; trace=\n{tr}");
        });
    assert_eq!(fin["state"], "success", "{fin}");
    assert_eq!(model.requests().len(), 2);

    let evs = validate_trace(&root, &conv);
    assert!(evs
        .iter()
        .any(|e| e["type"] == "steer.applied" && e["at"] == "before_final"));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_run_stop_and_interrupt_priority_ahead_of_fifo_queue() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let hold1_started = Arc::new(Notify::new());
    let hold1_release = Arc::new(Notify::new());
    let hold2_started = Arc::new(Notify::new());
    let hold2_release = Arc::new(Notify::new());

    let model = MockModel::start().await;
    model.push(MockReply::Hold {
        reply: "Never".into(),
        started: hold1_started.clone(),
        release: hold1_release.clone(),
    });
    model.push(MockReply::Hold {
        reply: "Second hold".into(),
        started: hold2_started.clone(),
        release: hold2_release.clone(),
    });
    model.push(MockReply::Text("Interrupted priority reply".into()));
    model.push(MockReply::Text("FIFO queued reply".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    let sse_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (sub_tx, sub_rx) = std::sync::mpsc::channel();
    let sse_out = sse_events.clone();
    let c_sse = d.client();
    let cv_sse = conv.clone();
    std::thread::spawn(move || {
        let events = c_sse.events(&format!("conv={cv_sse}")).unwrap();
        sub_tx.send(()).unwrap();
        for ev in events {
            let Ok(v) = ev else { break };
            sse_out.lock().unwrap().push(v);
        }
    });
    sub_rx.recv().unwrap();

    // 1. Start run 1 and send bare "stop" -> disposition: "stopped", immediate cancelling -> cancelled.
    let (_, b1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Start task 1"})),
            )
            .unwrap()
        }
    })
    .await;
    let run1 = b1["run"].as_str().unwrap().to_string();
    hold1_started.notified().await;

    let (st_stop, b_stop) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "stop", "client_message_id": "stop-1"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_stop, 202, "{b_stop}");
    assert_eq!(b_stop["disposition"], "stopped", "{b_stop}");
    assert_eq!(b_stop["target_run"], run1);

    let r1_done = wait_run(&d, &run1).await;
    assert_eq!(r1_done["state"], "cancelled", "{r1_done}");

    // "stop" user message is kept in GET /messages with disposition: "stopped".
    let hist = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
                .unwrap()
        }
    })
    .await;
    assert!(hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "user"
            && m["content"] == "stop"
            && m["disposition"] == "stopped"
            && m["client_message_id"] == "stop-1"));

    // 2. Start run 2, queue a FIFO item (run_fifo), then send mode: "interrupt" (run_int).
    let (_, b2) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Start task 2"})),
            )
            .unwrap()
        }
    })
    .await;
    let run2 = b2["run"].as_str().unwrap().to_string();
    hold2_started.notified().await;

    let (st_q, b_q) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "after that, do FIFO", "mode": "queue"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_q, 202);
    assert_eq!(b_q["disposition"], "queued");
    assert_eq!(b_q["queued"], true);
    let run_fifo = b_q["run"].as_str().unwrap().to_string();

    let (st_int, b_int) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "scratch that, do urgent instead", "mode": "interrupt"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_int, 202, "{b_int}");
    assert_eq!(b_int["disposition"], "interrupted", "{b_int}");
    assert_eq!(b_int["target_run"], run2);
    assert_eq!(b_int["queued"], false);
    let run_int = b_int["run"].as_str().unwrap().to_string();

    let r2_done = wait_run(&d, &run2).await;
    assert_eq!(r2_done["state"], "cancelled");
    let r_int_done = wait_run(&d, &run_int).await;
    assert_eq!(r_int_done["state"], "success");
    let r_fifo_done = wait_run(&d, &run_fifo).await;
    assert_eq!(r_fifo_done["state"], "success");

    // Verify `cancelling` was emitted on SSE, and `run_int` ran BEFORE `run_fifo`!
    let evs = validate_trace(&root, &conv);
    let started_order: Vec<&str> = evs
        .iter()
        .filter(|e| e["type"] == "run.start")
        .map(|e| e["run"].as_str().unwrap())
        .collect();
    assert_eq!(
        started_order,
        vec![
            run1.as_str(),
            run2.as_str(),
            run_int.as_str(),
            run_fifo.as_str()
        ]
    );

    let sse = sse_events.lock().unwrap().clone();
    assert!(sse.iter().any(|e| e["type"] == "run"
        && e["run"]["id"] == run1
        && e["run"]["state"] == "cancelling"));
    assert!(sse.iter().any(|e| e["type"] == "run"
        && e["run"]["id"] == run2
        && e["run"]["state"] == "cancelling"));

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coding_workflow_stage_boundary_steer_and_late_race_promotion() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);

    // Minimal MCP server supporting exeat.exec, exeat.write, exeat.read for coding workflow.
    let mcp_sh = tmp.path().join("exeat-mcp.py");
    std::fs::write(
        &mcp_sh,
        format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, sys
PROJ = {:?}
def respond(req_id, result):
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": req_id, "result": result}}) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        respond(rid, {{"protocolVersion": "2025-06-18", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "mock-exeat", "version": "0"}}}})
    elif m == "tools/list":
        respond(rid, {{"tools": [
            {{"name": "read", "description": "Read", "inputSchema": {{"type": "object", "properties": {{"path": {{"type": "string"}}}}, "required": ["path"]}}, "annotations": {{"readOnlyHint": True}}}},
            {{"name": "write", "description": "Write", "inputSchema": {{"type": "object", "properties": {{"path": {{"type": "string"}}, "content": {{"type": "string"}}}}, "required": ["path", "content"]}}}},
            {{"name": "exec", "description": "Exec", "inputSchema": {{"type": "object", "properties": {{"command": {{"type": "string"}}}}, "required": ["command"]}}}}
        ]}})
    elif m == "tools/call":
        p = msg.get("params", {{}})
        name = p.get("name")
        args = p.get("arguments", {{}})
        if name == "write":
            rel = args["path"].lstrip("/")
            full = os.path.join(PROJ, rel)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w") as f:
                f.write(args["content"])
            respond(rid, {{"content": [{{"type": "text", "text": f"wrote {{rel}}"}}], "isError": False}})
        elif name == "read":
            rel = args["path"].lstrip("/")
            full = os.path.join(PROJ, rel)
            with open(full) as f:
                respond(rid, {{"content": [{{"type": "text", "text": f.read()}}], "isError": False}})
        elif name == "exec":
            proc = subprocess.run(["sh", "-c", args["command"]], cwd=PROJ, capture_output=True)
            sout = proc.stdout.decode("utf-8", errors="surrogateescape")
            serr = proc.stderr.decode("utf-8", errors="surrogateescape")
            text = "exit code %d\n" % proc.returncode
            if sout:
                text += sout
                if not sout.endswith("\n"):
                    text += "\n"
            if serr.strip():
                text += "[stderr]\n" + serr
            respond(rid, {{"content": [{{"type": "text", "text": text}}], "isError": proc.returncode != 0}})
"#,
            proj.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mcp_sh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ex_sock = tmp.path().join("exeat.sock");
    let _ex = start_mock_exeat(&ex_sock, 0).await;
    let _guard = ExeatEnvGuard::set(&ex_sock);

    let review_hold_started = Arc::new(Notify::new());
    let review_hold_release = Arc::new(Notify::new());

    let model = MockModel::start().await;
    // 1. Planner
    model.push(MockReply::Text(
        "## Goal\nReturn 42 in src/lib.rs\n\n## Deliverables\n- `src/lib.rs`\n\n## Required tests\n- none\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Update src/lib.rs\n".into(),
    ));
    // 2. Coder (calls exeat__write)
    model.push(MockReply::ToolCalls(vec![(
        "exeat__write".into(),
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}),
    )]));
    // 3. Coder final summary
    model.push(MockReply::Text("Updated src/lib.rs.".into()));
    // 4. Reviewer (holds so we can send steer during Review!) -> returns approve, which must redirect to Revise!
    model.push(MockReply::Hold {
        reply: r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#.into(),
        started: review_hold_started.clone(),
        release: review_hold_release.clone(),
    });
    // 5. Revise stage (runs because steer arrived during Review!; must call a tool)
    model.push(MockReply::ToolCalls(vec![(
        "exeat__write".into(),
        json!({"path": "src/lib.rs", "content": "/// Returns 42.\npub fn answer() -> i32 { 42 }\n"}),
    )]));
    model.push(MockReply::Text("Revised with user guidance.".into()));
    // 6. ReReview stage -> approves!
    model.push(MockReply::Text(
        r#"{"verdict":"approve","summary":"Approved after steer.","blockers":[]}"#.into(),
    ));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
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
conversations:
  auto_title: false
"#,
        model.base_url,
        proj.display(),
        mcp_sh.display(),
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    let (st1, b1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st1, 202, "{b1}");
    let run1 = b1["run"].as_str().unwrap().to_string();

    // Wait until Reviewer stage is held, then steer!
    if tokio::time::timeout(Duration::from_secs(10), review_hold_started.notified())
        .await
        .is_err()
    {
        let r = blocking({
            let c = d.client();
            let rid = run1.clone();
            move || c.call("GET", &format!("/v1/runs/{rid}"), None).unwrap()
        })
        .await;
        let tr = std::fs::read_to_string(root.join("sessions").join(&conv).join("trace.jsonl"))
            .unwrap_or_default();
        panic!(
            "review_hold_started timed out; run={r:?}; reqs={:?}; trace=\n{tr}",
            model.requests().len()
        );
    }
    let (st_steer, b_steer) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "also add a doc comment", "mode": "steer"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_steer, 202, "{b_steer}");
    assert_eq!(b_steer["disposition"], "steered");
    review_hold_release.notify_one();

    let fin = tokio::time::timeout(Duration::from_secs(8), wait_run(&d, &run1))
        .await
        .unwrap_or_else(|_| {
            let tr = std::fs::read_to_string(root.join("sessions").join(&conv).join("trace.jsonl"))
                .unwrap_or_default();
            panic!("wait_run(&run1) timed out; trace=\n{tr}");
        });
    assert_eq!(fin["state"], "success", "{fin}");

    let evs = validate_trace(&root, &conv);
    assert!(evs.iter().any(|e| e["type"] == "steer.applied"
        && e["at"] == "stage_boundary"
        && e["stage"] == "revise"));
    // Verify Revise prompt received the steered guidance.
    let reqs = model.requests();
    assert!(
        reqs.iter()
            .any(|r| r.to_string().contains("also add a doc comment")),
        "steer guidance never reached revise prompt"
    );

    // Retry the race a few times until the late steer is promoted, so the ordering
    // assertions below always run against a real promotion.
    let mut promoted_seen = false;
    for _attempt in 0..12 {
        // Part 2: Race condition test — steer lands right as a fast run finishes naturally -> steer.rejected(run_ended) + promoted_run!
        let finish_first = Arc::new(Notify::new());
        let finish_gate = Arc::new(Notify::new());
        model.push(MockReply::SlowChunks {
            chunks: vec!["Done".into()],
            delay_ms: 0,
            first_chunk_sent: finish_first.clone(),
            gate: Some(finish_gate.clone()),
        });
        // Promoted run reply:
        model.push(MockReply::Text("Promoted run answer.".into()));

        let conv2 = blocking({
            let c = d.client();
            move || c.create_conversation().unwrap()
        })
        .await;
        let (_, b_race) = blocking({
            let c = d.client();
            let cv = conv2.clone();
            move || {
                c.request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "Quick chat", "workflow": "chat"})),
                )
                .unwrap()
            }
        })
        .await;
        let run_race = b_race["run"].as_str().unwrap().to_string();
        if tokio::time::timeout(Duration::from_secs(10), finish_first.notified())
            .await
            .is_err()
        {
            let tr =
                std::fs::read_to_string(root.join("sessions").join(&conv2).join("trace.jsonl"))
                    .unwrap_or_default();
            panic!("finish_first timed out; trace=\n{tr}");
        }
        // Wait until Checkpoint 3 has just checked and model call completed? Even simpler:
        // use a tiny race window OR verify run_ended promotion when steer arrives during teardown:
        // Here we send steer right as gate releases; either Checkpoint 3 applies it (`before_final`)
        // OR teardown promotes it (`steer.rejected` `run_ended` + `promoted_run`). Both preserve the message!
        finish_gate.notify_one();
        let (_, b_late) = blocking({
            let c = d.client();
            let cv = conv2.clone();
            move || {
                c.request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "One more detail", "mode": "steer"})),
                )
                .unwrap()
            }
        })
        .await;
        assert!(b_late["run"].as_str().is_some());
        let _ = wait_run(&d, &run_race).await;
        // Wait for any promoted/queued follow-up to complete too.
        'wait: for _ in 0..100 {
            let hist = blocking({
                let c = d.client();
                let cv = conv2.clone();
                move || {
                    c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
                        .unwrap()
                }
            })
            .await;
            if hist.get("active_run").is_none() && hist.get("queued").is_none() {
                let msgs = hist["messages"].as_array().unwrap();
                if msgs.iter().any(|m| m["content"] == "One more detail")
                    && msgs.iter().filter(|m| m["role"] == "assistant").count() >= 1
                {
                    break 'wait;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let evs2 = validate_trace(&root, &conv2);
        assert!(
            evs2.iter()
                .any(|e| e["type"] == "message" && e["content"] == "One more detail"),
            "late steer message must never be lost: {evs2:?}"
        );
        // When the late steer was promoted into a follow-up run, that run must see it as the
        // newest user turn: after the previous run's final reply, in history and as the goal.
        let promoted = evs2
            .iter()
            .find(|e| e["type"] == "steer.rejected" && e["promoted_run"].is_string())
            .and_then(|e| e["promoted_run"].as_str())
            .map(str::to_string);
        if let Some(promoted) = promoted {
            let hist = blocking({
                let c = d.client();
                let cv = conv2.clone();
                move || {
                    c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
                        .unwrap()
                }
            })
            .await;
            let msgs = hist["messages"].as_array().unwrap();
            let steer_at = msgs
                .iter()
                .position(|m| m["content"] == "One more detail")
                .unwrap();
            let done_at = msgs
                .iter()
                .position(|m| m["role"] == "assistant" && m["content"] == "Done")
                .unwrap();
            assert!(
                steer_at > done_at,
                "promoted steer must follow the reply: {msgs:?}"
            );
            assert_eq!(
                msgs.iter()
                    .filter(|m| m["content"] == "One more detail")
                    .count(),
                1,
                "{msgs:?}"
            );
            let is_done =
                |m: &Value| m["role"] == "assistant" && m["content"].as_str() == Some("Done");
            let req = model
                .requests()
                .into_iter()
                .find(|r| {
                    r["messages"].as_array().is_some_and(|ms| {
                        ms.iter().any(is_done)
                            && ms.iter().any(|m| {
                                m["role"] == "user"
                                    && m["content"]
                                        .as_str()
                                        .is_some_and(|c| c.contains("One more detail"))
                            })
                    })
                })
                .unwrap_or_else(|| panic!("no model request for promoted run {promoted}"));
            let rm = req["messages"].as_array().unwrap();
            let last_user = rm
                .iter()
                .rev()
                .find(|m| m["role"] == "user")
                .and_then(|m| m["content"].as_str())
                .unwrap_or("");
            assert!(
                last_user.contains("One more detail"),
                "promoted run's newest user turn must be the steer: {req}"
            );
            let done_idx = rm.iter().position(is_done).unwrap();
            let steer_idx = rm
                .iter()
                .rposition(|m| {
                    m["role"] == "user"
                        && m["content"]
                            .as_str()
                            .is_some_and(|c| c.contains("One more detail"))
                })
                .unwrap();
            assert!(steer_idx > done_idx, "{req}");
        }
        let evs_try = validate_trace(&root, &conv2);
        if evs_try
            .iter()
            .any(|e| e["type"] == "steer.rejected" && e["promoted_run"].is_string())
        {
            promoted_seen = true;
            break;
        }
    }
    assert!(promoted_seen, "no late steer was promoted in 12 attempts");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscription_cli_steer_continuation_and_interrupt() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let ex_sock = tmp.path().join("exeat.sock");
    let ex = start_mock_exeat(&ex_sock, 0).await;
    let _guard = ExeatEnvGuard::set(&ex_sock);

    let yaml = r#"schema: 1
models:
  default: agent/claude
  aliases:
    local/unused: { base_url: "http://127.0.0.1:1/v1", model: "unused" }
conversations:
  auto_title: false
"#;
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    // 1. Held CLI turn + auto-redirect ("wait, actually use Postgres") -> interrupts & calls /stop!
    ex.sub_replies
        .lock()
        .unwrap()
        .push_back(("First CLI held".into(), true));
    ex.sub_replies
        .lock()
        .unwrap()
        .push_back(("Replacement Postgres reply".into(), false));

    let (_, b1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Set up database"})),
            )
            .unwrap()
        }
    })
    .await;
    let run1 = b1["run"].as_str().unwrap().to_string();
    ex.session_started.notified().await;
    // Wait until backend updates from Starting to SubscriptionCli.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (st_red, b_red) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "wait, actually use Postgres"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_red, 202, "{b_red}");
    assert_eq!(b_red["disposition"], "interrupted", "{b_red}");
    let run2 = b_red["run"].as_str().unwrap().to_string();

    let r1 = wait_run(&d, &run1).await;
    let r2 = wait_run(&d, &run2).await;
    assert_eq!(r1["state"], "cancelled", "{r1}");
    assert_eq!(r2["state"], "success", "{r2}");
    assert!(
        !ex.stops.lock().unwrap().is_empty(),
        "exeat /stop must be called"
    );

    // 2. Explicit mode: "steer" on SubscriptionCli -> continuation turn (`after_cli_turn`).
    ex.sub_replies
        .lock()
        .unwrap()
        .push_back(("Initial CLI part".into(), true));
    ex.sub_replies
        .lock()
        .unwrap()
        .push_back(("Continuation CLI part".into(), false));

    let (_, b3) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Write summary"})),
            )
            .unwrap()
        }
    })
    .await;
    let run3 = b3["run"].as_str().unwrap().to_string();
    // Wait for this message's own session, the third. `session_started` still holds the
    // signal from the second one, which nothing waited for.
    for _ in 0..500 {
        if ex.sessions.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ex.sessions.lock().unwrap().len(), 3);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (st_s, b_s) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "include examples", "mode": "steer"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_s, 202, "{b_s}");
    assert_eq!(b_s["disposition"], "steered", "{b_s}");

    // Complete the first held session cleanly (`exit_code: 0`) so continuation runs.
    {
        let mut list = ex.sessions.lock().unwrap();
        if let Some(last) = list.last_mut() {
            last["status"] = json!("exited");
            last["exit_code"] = json!(0);
        }
    }
    let r3 = wait_run(&d, &run3).await;
    assert_eq!(r3["state"], "success", "{r3}");

    let evs = validate_trace(&root, &conv);
    assert!(evs
        .iter()
        .any(|e| e["type"] == "steer.applied" && e["at"] == "after_cli_turn"));

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_shot_create_conversation_and_health_capabilities() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();

    let model = MockModel::start().await;
    model.push(MockReply::Text("One shot ok.".into()));
    model.push(MockReply::Text("Model synonym ok.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m1
  aliases:
    local/m1: {{ base_url: "{}", model: "qwen3" }}
    local/m2: {{ base_url: "{}", model: "qwen3-alt" }}
conversations:
  auto_title: false
"#,
        model.base_url, model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;

    // 1. GET /v1/health exposes fast_submit, mid_run_steer, create_and_send.
    let health = blocking({
        let c = d.client();
        move || c.call("GET", "/v1/health", None).unwrap()
    })
    .await;
    let caps: Vec<&str> = health["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(caps.contains(&"fast_submit"), "{caps:?}");
    assert!(caps.contains(&"mid_run_steer"), "{caps:?}");
    assert!(caps.contains(&"create_and_send"), "{caps:?}");

    // 2. Backwards-compatible `{}` returns 201 {id, created}.
    let (st_compat, compat) = blocking({
        let c = d.client();
        move || {
            c.request("POST", "/v1/conversations", Some(&json!({})))
                .unwrap()
        }
    })
    .await;
    assert_eq!(st_compat, 201, "{compat}");
    assert!(compat["id"].as_str().unwrap().starts_with("conv_"));
    assert!(compat["created"].is_string());
    assert!(compat.get("receipt").is_none());

    // 3. One-shot `{title, alias, message: {...}}` returns 201 with receipt & starts run in 1 RTT.
    let (st_one, one) = blocking({
        let c = d.client();
        move || {
            c.request(
                "POST",
                "/v1/conversations",
                Some(&json!({
                    "title": "Postgres migration",
                    "alias": "local/m2",
                    "message": {
                        "content": "Help me migrate",
                        "client": "kip",
                        "client_message_id": "oneshot-1",
                        "mode": "auto"
                    }
                })),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_one, 201, "{one}");
    assert_eq!(one["alias"], "local/m2");
    assert_eq!(one["disposition"], "started");
    let run1 = one["run"].as_str().unwrap().to_string();
    assert_eq!(one["receipt"]["run"], run1);
    assert_eq!(one["receipt"]["alias"], "local/m2");
    assert_eq!(one["receipt"]["client_message_id"], "oneshot-1");
    let r1 = wait_run(&d, &run1).await;
    assert_eq!(r1["state"], "success", "{r1}");

    // Check title & per-conv alias persisted.
    let conv_id = one["id"].as_str().unwrap().to_string();
    let list = blocking({
        let c = d.client();
        move || c.call("GET", "/v1/conversations", None).unwrap()
    })
    .await;
    let row = list["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == conv_id)
        .unwrap();
    assert_eq!(row["title"], "Postgres migration");
    assert_eq!(row["alias"], "local/m2");

    // 4. `model` fallback synonym accepted when `alias` is omitted.
    let (st_syn, syn) = blocking({
        let c = d.client();
        move || {
            c.request(
                "POST",
                "/v1/conversations",
                Some(&json!({
                    "model": "local/m2",
                    "message": {"content": "Via model synonym"}
                })),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_syn, 201, "{syn}");
    assert_eq!(syn["alias"], "local/m2");
    let _ = wait_run(&d, syn["run"].as_str().unwrap()).await;

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_conversations_with_the_same_first_message_get_distinct_plan_files() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let model = MockModel::start().await;
    for _ in 0..4 {
        model.push(MockReply::Text("ok".into()));
    }
    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();
    let d = Daemon::start(&root).await;

    let mut convs = Vec::new();
    let mut runs = Vec::new();
    for _ in 0..2 {
        let conv = blocking({
            let c = d.client();
            move || c.create_conversation().unwrap()
        })
        .await;
        let (_, b) = blocking({
            let c = d.client();
            let cv = conv.clone();
            move || {
                c.request(
                    "POST",
                    &format!("/v1/conversations/{cv}/messages"),
                    Some(&json!({"content": "Same first message", "workflow": "chat"})),
                )
                .unwrap()
            }
        })
        .await;
        convs.push(conv);
        runs.push(b);
    }
    let p0 = runs[0]["plan"].as_str().unwrap().to_string();
    let p1 = runs[1]["plan"].as_str().unwrap().to_string();
    assert_ne!(
        p0, p1,
        "two conversations must not share a plan file: {runs:?}"
    );
    for r in &runs {
        let _ = wait_run(&d, r["run"].as_str().unwrap()).await;
    }
    for (conv, plan) in convs.iter().zip([&p0, &p1]) {
        let text = std::fs::read_to_string(root.join(plan)).unwrap();
        assert!(
            text.contains(&format!("conv: {conv}")),
            "{plan} was overwritten by another conversation:\n{text}"
        );
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_shot_create_rejects_message_attachments() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let model = MockModel::start().await;
    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();
    let d = Daemon::start(&root).await;
    let (st, b) = blocking({
        let c = d.client();
        move || {
            c.request(
                "POST",
                "/v1/conversations",
                Some(&json!({"message": {"content": "look", "attachments": ["att_nope"]}})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st, 400, "{b}");
    assert!(
        b["error"]
            .as_str()
            .unwrap_or("")
            .contains("uploaded to an existing conversation"),
        "{b}"
    );
    let list = blocking({
        let c = d.client();
        move || c.call("GET", "/v1/conversations", None).unwrap()
    })
    .await;
    assert!(
        list["conversations"].as_array().unwrap().is_empty(),
        "{list}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steered_attachment_in_an_isolated_workspace_gets_its_real_bytes() {
    let _g = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    // No exeat.tools / exeat.projects: the conversation gets an isolated workspace, and the
    // scoped config has no exeat project folder.
    std::env::remove_var("EXEAT_SOCKET");

    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    let model = MockModel::start().await;
    model.push(MockReply::Hold {
        reply: "First reply.".into(),
        started: hold_started.clone(),
        release: hold_release.clone(),
    });
    model.push(MockReply::Text("Steered reply.".into()));

    let yaml = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{}", model: "qwen3" }}
conversations:
  auto_title: false
"#,
        model.base_url
    );
    std::fs::write(root.join("config.yaml"), yaml).unwrap();

    let d = Daemon::start(&root).await;
    let conv = blocking({
        let c = d.client();
        move || c.create_conversation().unwrap()
    })
    .await;

    let (st1, b1) = blocking({
        let c = d.client();
        let cv = conv.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Hold on", "workflow": "chat"})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st1, 202, "{b1}");
    let run1 = b1["run"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(10), hold_started.notified())
        .await
        .expect("first model call held");

    let payload = b"steer attachment contents: 0123456789".to_vec();
    let att_id = {
        let sock = d.socket.clone();
        let cv = conv.clone();
        let payload = payload.clone();
        blocking(move || {
            use std::io::{Read, Write};
            let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            let head = format!(
                "POST /v1/conversations/{cv}/attachments?name=steer-note.txt HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            s.write_all(&payload).unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            let (_, body) = buf.split_once("\r\n\r\n").unwrap();
            let v: Value = serde_json::from_str(body).unwrap();
            v["id"].as_str().unwrap().to_string()
        })
        .await
    };

    let (st_s, b_s) = blocking({
        let c = d.client();
        let cv = conv.clone();
        let aid = att_id.clone();
        move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "Also read this note", "mode": "steer", "attachments": [aid]})),
            )
            .unwrap()
        }
    })
    .await;
    assert_eq!(st_s, 202, "{b_s}");
    assert_eq!(b_s["disposition"], "steered", "{b_s}");
    hold_release.notify_one();

    let fin = tokio::time::timeout(Duration::from_secs(15), wait_run(&d, &run1))
        .await
        .expect("run finished");
    assert_eq!(fin["state"], "success", "{fin}");

    let uploads = root.join("workspaces").join(&conv).join(".kip/uploads");
    let files: Vec<PathBuf> = std::fs::read_dir(&uploads)
        .unwrap_or_else(|e| panic!("no uploads dir {}: {e}", uploads.display()))
        .map(|e| e.unwrap().path())
        .collect();
    let note = files
        .iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("steer-note"))
        })
        .unwrap_or_else(|| panic!("steer attachment not copied: {files:?}"));
    let bytes = std::fs::read(note).unwrap();
    assert!(
        !bytes.is_empty(),
        "steered attachment stayed a 0-byte placeholder"
    );
    assert_eq!(bytes, payload, "steered attachment content mismatch");

    let evs = validate_trace(&root, &conv);
    assert!(evs.iter().any(|e| e["type"] == "steer.applied"), "{evs:?}");
    d.stop().await;
}
