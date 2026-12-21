//! E2E: a chat turn finds the person's connected GitHub on its own (issue #105).
//!
//! With GitHub connected in exeat, a fresh chat turn gets the `github.*` tools and a short
//! connected-account note, and can list the account's owners and repositories and read a
//! GitHub Project (the roadmap) with its items' Status, without asking for links or a `gh`
//! sign-in. Covered on both paths a chat turn takes:
//!
//! a) a direct HTTP model turn (a scripted OpenAI-compatible model on loopback);
//! b) a subscription CLI turn (`agent/claude`) whose tools are served over the MCP bridge: the
//!    mock exeat connects to the bridge socket itself and speaks newline-delimited JSON-RPC.
//!    It finds the socket from `mcp_bridge_socket` in the run body (exeat containers) or, on
//!    the host CLI path, from the `--mcp-config` file planloopd passes to the CLI;
//! c) GitHub not connected (or its tools turned off): no tools and no note.
//!
//! exeat (`/v1/connections/github`) and GitHub's REST API are mocks: a Unix socket and a
//! loopback HTTP server. No token exists anywhere in these tests.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, oneshot};

/// Serializes the tests: they set process-wide `EXEAT_SOCKET` and `PLANLOOP_GITHUB_API_URL`.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A sign-in code in exeat's status; it must never reach a model or a trace.
const SIGN_IN_CODE: &str = "WXYZ-9876";

// ---------- scripted local OpenAI-compatible model ----------

#[derive(Clone, Default)]
struct ScriptedModel {
    queue: Arc<Mutex<VecDeque<Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ScriptedModel {
    fn tool(&self, name: &str, args: Value) {
        self.queue
            .lock()
            .unwrap()
            .push_back(json!({"tool": name, "args": args}));
    }
    fn text(&self, s: &str) {
        self.queue.lock().unwrap().push_back(json!({"text": s}));
    }
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn sse(v: Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {v}\n\n")))
}

async fn completions(State(st): State<ScriptedModel>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.requests.lock().unwrap().push(v);
    let next = st
        .queue
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| json!({"text": "Done."}));
    let mut chunks = Vec::new();
    if let Some(name) = next["tool"].as_str() {
        chunks.push(sse(
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "call_0", "type": "function",
                "function": {"name": name, "arguments": next["args"].to_string()}
            }]}}]}),
        ));
        chunks.push(sse(
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        ));
    } else {
        chunks.push(sse(
            json!({"choices": [{"index": 0, "delta": {"content": next["text"]}}]}),
        ));
        chunks.push(sse(
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ));
    }
    chunks.push(sse(
        json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}),
    ));
    chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

async fn start_model() -> (String, ScriptedModel) {
    let script = ScriptedModel::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(script.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    (format!("http://127.0.0.1:{port}/v1"), script)
}

// ---------- mock GitHub REST API (public, unauthenticated) ----------

#[derive(Clone, Default)]
struct MockGithub {
    base: Arc<Mutex<String>>,
    /// Every request: path with query, and whether it carried credentials.
    requests: Arc<Mutex<Vec<(String, bool)>>>,
}

fn gh_record(st: &MockGithub, path: &str, query: &Option<String>, headers: &HeaderMap) {
    let full = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let creds = headers.contains_key("authorization") || headers.contains_key("cookie");
    st.requests.lock().unwrap().push((full, creds));
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(
            json!({"message": "Not Found", "documentation_url": "https://docs.github.com/rest"}),
        ),
    )
        .into_response()
}

async fn gh_user_orgs(
    State(st): State<MockGithub>,
    AxPath(user): AxPath<String>,
    RawQuery(q): RawQuery,
    h: HeaderMap,
) -> Response {
    gh_record(&st, &format!("/users/{user}/orgs"), &q, &h);
    if user != "dana" {
        return not_found();
    }
    axum::Json(json!([
        {"login": "acme", "id": 1, "url": "https://api.github.com/orgs/acme", "avatar_url": "https://avatars/x"},
    ]))
    .into_response()
}

async fn gh_user_repos(
    State(st): State<MockGithub>,
    AxPath(user): AxPath<String>,
    RawQuery(q): RawQuery,
    h: HeaderMap,
) -> Response {
    gh_record(&st, &format!("/users/{user}/repos"), &q, &h);
    if user != "acme" {
        return not_found();
    }
    let repo = |name: &str, desc: &str, lang: &str| {
        json!({
            "id": 7, "name": name, "full_name": format!("acme/{name}"),
            "owner": {"login": "acme", "avatar_url": "https://avatars/x", "gravatar_id": ""},
            "description": desc, "language": lang, "private": false, "fork": false,
            "archived": false, "pushed_at": "2026-12-01T10:00:00Z",
            "html_url": format!("https://github.com/acme/{name}"), "open_issues_count": 4,
        })
    };
    axum::Json(json!([
        repo("web", "The acme storefront", "TypeScript"),
        repo("api", "Billing and orders API", "Rust"),
        repo("docs", "Public handbook", "Markdown"),
    ]))
    .into_response()
}

fn project(number: u64, title: &str, closed: bool) -> Value {
    json!({
        "id": 100 + number, "node_id": "PVT_x", "number": number, "title": title,
        "short_description": format!("{title} for acme"), "closed": closed, "public": true,
        "owner": {"login": "acme", "avatar_url": "https://avatars/x"},
        "creator": {"login": "dana", "avatar_url": "https://avatars/x"},
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
        "readme": "Where acme is heading in 2027.",
    })
}

async fn gh_projects(
    State(st): State<MockGithub>,
    AxPath((kind, owner)): AxPath<(String, String)>,
    RawQuery(q): RawQuery,
    h: HeaderMap,
) -> Response {
    gh_record(&st, &format!("/{kind}/{owner}/projectsV2"), &q, &h);
    match (kind.as_str(), owner.as_str()) {
        ("orgs", "acme") => axum::Json(json!([
            project(1, "Roadmap 2027", false),
            project(2, "Old board", true),
        ]))
        .into_response(),
        ("users", "dana") => axum::Json(json!([])).into_response(),
        _ => not_found(),
    }
}

async fn gh_project(
    State(st): State<MockGithub>,
    AxPath((kind, owner, number)): AxPath<(String, String, String)>,
    RawQuery(q): RawQuery,
    h: HeaderMap,
) -> Response {
    gh_record(&st, &format!("/{kind}/{owner}/projectsV2/{number}"), &q, &h);
    if kind == "orgs" && owner == "acme" && number == "1" {
        return axum::Json(project(1, "Roadmap 2027", false)).into_response();
    }
    not_found()
}

async fn gh_project_part(
    State(st): State<MockGithub>,
    AxPath((kind, owner, number, part)): AxPath<(String, String, String, String)>,
    RawQuery(q): RawQuery,
    h: HeaderMap,
) -> Response {
    gh_record(
        &st,
        &format!("/{kind}/{owner}/projectsV2/{number}/{part}"),
        &q,
        &h,
    );
    if !(kind == "orgs" && owner == "acme" && number == "1") {
        return not_found();
    }
    match part.as_str() {
        "fields" => axum::Json(json!([
            {"id": 11, "node_id": "F1", "name": "Title", "data_type": "title"},
            {"id": 12, "node_id": "F2", "name": "Status", "data_type": "single_select", "options": [
                {"id": "a", "name": {"raw": "Todo", "html": "Todo"}, "color": "GRAY"},
                {"id": "b", "name": {"raw": "In progress", "html": "In progress"}, "color": "YELLOW"},
                {"id": "c", "name": {"raw": "Done", "html": "Done"}, "color": "GREEN"}
            ]},
            {"id": 13, "node_id": "F3", "name": "Target date", "data_type": "date"}
        ]))
        .into_response(),
        "items" => {
            let status = |s: &str| {
                json!({"id": 12, "name": "Status", "data_type": "single_select",
                    "value": {"id": "x", "name": {"raw": s, "html": s}, "color": "GRAY"}})
            };
            let issue = |n: u64, title: &str, repo: &str, s: &str| {
                json!({
                    "id": n, "node_id": "PVTI_x", "content_type": "Issue",
                    "creator": {"login": "dana", "avatar_url": "https://avatars/x"},
                    "content": {
                        "title": title, "number": n, "state": "open",
                        "html_url": format!("https://github.com/acme/{repo}/issues/{n}"),
                        "repository_url": format!("https://api.github.com/repos/acme/{repo}"),
                        "user": {"login": "dana", "avatar_url": "https://avatars/x"},
                        "assignees": [{"login": "dana", "avatar_url": "https://avatars/x"}],
                        "labels": [{"name": "roadmap", "color": "fff"}],
                        "body": "long body text that should not be sent"
                    },
                    "fields": [
                        {"id": 11, "name": "Title", "data_type": "title", "value": {"raw": title, "html": title}},
                        status(s),
                        {"id": 13, "name": "Target date", "data_type": "date", "value": "2027-03-31"}
                    ]
                })
            };
            let page2 = q.as_deref().is_some_and(|q| q.contains("after=p2"));
            if page2 {
                return axum::Json(json!([
                    {"id": 9, "content_type": "DraftIssue", "content": {"body": "x"},
                     "fields": [{"id": 11, "name": "Title", "data_type": "title", "value": {"raw": "Pricing page refresh", "html": "x"}}, status("Todo")]}
                ]))
                .into_response();
            }
            let base = st.base.lock().unwrap().clone();
            let next = format!(
                "<{base}/orgs/acme/projectsV2/1/items?per_page=100&after=p2>; rel=\"next\""
            );
            Response::builder()
                .header("content-type", "application/json")
                .header("link", next)
                .body(Body::from(
                    json!([
                        issue(42, "Ship billing v2", "api", "In progress"),
                        issue(43, "New checkout flow", "web", "Done"),
                    ])
                    .to_string(),
                ))
                .unwrap()
        }
        _ => not_found(),
    }
}

async fn start_github() -> MockGithub {
    let st = MockGithub::default();
    let app = Router::new()
        .route("/users/{user}/orgs", get(gh_user_orgs))
        .route("/users/{user}/repos", get(gh_user_repos))
        .route("/{kind}/{owner}/projectsV2", get(gh_projects))
        .route("/{kind}/{owner}/projectsV2/{number}", get(gh_project))
        .route(
            "/{kind}/{owner}/projectsV2/{number}/{part}",
            get(gh_project_part),
        )
        .with_state(st.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    *st.base.lock().unwrap() = format!("http://127.0.0.1:{port}");
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    st
}

// ---------- mock exeat on a Unix socket ----------

#[derive(Clone)]
struct MockSession {
    id: String,
    status: String,
    exit_code: Option<i64>,
    log: String,
}

#[derive(Clone)]
struct MockExeat {
    connected: Arc<Mutex<bool>>,
    connection_hits: Arc<Mutex<usize>>,
    events: broadcast::Sender<Value>,
    sessions: Arc<Mutex<Vec<MockSession>>>,
    run_requests: Arc<Mutex<Vec<Value>>>,
    /// JSON-RPC answers the mock CLI got from the MCP bridge, by request id.
    bridge: Arc<Mutex<Vec<Value>>>,
}

async fn ex_health() -> Response {
    axum::Json(json!({
        "ok": true, "name": "exeat", "session": "ses_gh",
        "capabilities": ["approvals", "egress.v1", "mcp_bridge"],
        "egress": {"providers": []}
    }))
    .into_response()
}

async fn ex_setup() -> Response {
    axum::Json(json!({
        "ready": true,
        "agents": [
            {"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription", "subscription_signed_in": true}
        ],
        "mcp_bridge": true
    }))
    .into_response()
}

async fn ex_addons() -> Response {
    axum::Json(json!({
        "agents": [{"name": "claude", "title": "Claude Code", "installed": true, "signed_in": true}],
        "addons": []
    }))
    .into_response()
}

async fn ex_github(State(st): State<MockExeat>) -> Response {
    *st.connection_hits.lock().unwrap() += 1;
    if *st.connected.lock().unwrap() {
        axum::Json(json!({
            "provider": "github",
            "state": "connected",
            "account": "dana",
            "account_name": "Dana Doe",
            "repositories": ["acme/web", "acme/api", "dana/notes"],
            "sign_in": {"code": SIGN_IN_CODE, "url": "https://github.com/login/device"}
        }))
        .into_response()
    } else {
        axum::Json(json!({"provider": "github", "state": "not_connected"})).into_response()
    }
}

async fn ex_events(State(st): State<MockExeat>) -> Response {
    let rx = st.events.subscribe();
    let s = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(v) => {
                    return Some((
                        Ok::<Bytes, Infallible>(Bytes::from(format!("data: {v}\n\n"))),
                        rx,
                    ))
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(s))
        .unwrap()
}

/// The bridge socket for a subscription run: exeat containers get it as
/// `mcp_bridge_socket`; the host CLI finds it in the `--mcp-config` file.
fn bridge_socket(body: &Value) -> Option<PathBuf> {
    if let Some(s) = body["mcp_bridge_socket"].as_str() {
        return Some(PathBuf::from(s));
    }
    let cmd: Vec<&str> = body["command"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let i = cmd.iter().position(|a| *a == "--mcp-config")?;
    let cfg: Value = serde_json::from_slice(&std::fs::read(cmd.get(i + 1)?).ok()?).ok()?;
    let args: Vec<&str> = cfg["mcpServers"]["planloop"]["args"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let j = args.iter().position(|a| *a == "--socket")?;
    Some(PathBuf::from(args.get(j + 1)?))
}

/// What the subscription CLI does with the bridged tools: initialize, list, then call the
/// GitHub tools the way a model would for "get to know the acme repos and the roadmap".
async fn drive_bridge(sock: PathBuf) -> Vec<Value> {
    let stream = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("connect to the MCP bridge socket");
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mock-cli", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "github__overview", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "github__list_repos", "arguments": {"owner": "acme"}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "github__list_projects", "arguments": {"owner": "acme"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "github__read_project", "arguments": {"owner": "acme", "number": 1}}}),
    ];
    let mut out = Vec::new();
    for req in requests {
        let mut line = req.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).await.unwrap();
        if req.get("id").is_none() {
            continue;
        }
        let answer = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("bridge answered in time")
            .unwrap()
            .expect("bridge answered");
        out.push(serde_json::from_str::<Value>(&answer).unwrap());
    }
    out
}

async fn ex_start_run(
    State(st): State<MockExeat>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    st.run_requests.lock().unwrap().push(body.clone());
    let n = st.run_requests.lock().unwrap().len();
    let sbx = format!("sbx_gh{n:04}");
    st.sessions.lock().unwrap().push(MockSession {
        id: sbx.clone(),
        status: "running".into(),
        exit_code: None,
        log: String::new(),
    });
    // Read the socket now: the CLI's MCP config file lives only while the turn runs.
    let sock = bridge_socket(&body);
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if let Some(sock) = sock {
            let answers = drive_bridge(sock).await;
            *st2.bridge.lock().unwrap() = answers;
        }
        let reply = "acme has web and api; the Roadmap 2027 project has billing v2 in progress.";
        let _ = st2
            .events
            .send(json!({"type": "output", "sandbox": sbx2, "delta": reply}));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mut list = st2.sessions.lock().unwrap();
        if let Some(s) = list.iter_mut().find(|s| s.id == sbx2) {
            s.log = reply.into();
            s.status = "exited".into();
            s.exit_code = Some(0);
        }
    });
    axum::Json(json!({"id": sbx, "status": "running", "agent": body["agent"]})).into_response()
}

async fn ex_sessions(State(st): State<MockExeat>) -> Response {
    let rows: Vec<Value> = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(|s| json!({"id": s.id, "status": s.status, "agent": "claude", "exit_code": s.exit_code, "last_line": s.log}))
        .collect();
    axum::Json(json!({"sessions": rows})).into_response()
}

async fn ex_log(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let text = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.log.clone())
        .unwrap_or_default();
    Response::builder()
        .header("content-type", "text/plain")
        .body(Body::from(text))
        .unwrap()
}

async fn ex_stop() -> Response {
    axum::Json(json!({"ok": true})).into_response()
}

async fn start_exeat(sock: &Path, connected: bool) -> MockExeat {
    let st = MockExeat {
        connected: Arc::new(Mutex::new(connected)),
        connection_hits: Default::default(),
        events: broadcast::channel(64).0,
        sessions: Default::default(),
        run_requests: Default::default(),
        bridge: Default::default(),
    };
    let app = Router::new()
        .route("/v1/health", get(ex_health))
        .route("/v1/setup", get(ex_setup))
        .route("/v1/addons", get(ex_addons))
        .route("/v1/connections/github", get(ex_github))
        .route("/v1/events", get(ex_events))
        .route("/v1/runs", post(ex_start_run))
        .route("/v1/sessions", get(ex_sessions).post(ex_start_run))
        .route("/v1/sessions/{id}/log", get(ex_log))
        .route("/v1/sessions/{id}/stop", post(ex_stop))
        .with_state(st.clone());
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    st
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
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() || handle.is_finished() {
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

    async fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(20), &mut self.handle)
            .await
            .expect("daemon shutdown hung")
            .unwrap()
            .unwrap();
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// Post one Kip message in a fresh conversation and wait for the run to end.
async fn chat(d: &Daemon, content: &str) -> (String, Value) {
    let sock = d.socket.clone();
    let content = content.to_string();
    let (conv, run) = blocking(move || {
        let c = Client::new(sock);
        let conv = c.create_conversation().unwrap();
        let posted = c
            .call(
                "POST",
                &format!("/v1/conversations/{conv}/messages"),
                Some(&json!({"content": content, "client": "kip"})),
            )
            .unwrap();
        (conv, posted["run"].as_str().unwrap().to_string())
    })
    .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let sock = d.socket.clone();
        let rid = run.clone();
        let r = blocking(move || {
            Client::new(sock)
                .call("GET", &format!("/v1/runs/{rid}"), None)
                .unwrap()
        })
        .await;
        let state = r["state"].as_str().unwrap_or("");
        if !matches!(state, "running" | "queued" | "") {
            return (conv, r);
        }
        assert!(std::time::Instant::now() < deadline, "run hung: {r}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn trace(root: &Path, conv: &str) -> (String, Vec<Value>) {
    let text = std::fs::read_to_string(root.join("sessions").join(conv).join("trace.jsonl"))
        .expect("trace.jsonl");
    let violations = validate_trace_replay(&text);
    assert!(violations.is_empty(), "{violations:?}\n{text}");
    let events = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (text, events)
}

fn tool_names(req: &Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

fn system_text(req: &Value) -> String {
    req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "system")
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tool results the model read, in order.
fn tool_messages(req: &Value) -> Vec<String> {
    req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str().map(str::to_string))
        .collect()
}

const GITHUB_FUNCS: [&str; 4] = [
    "github__overview",
    "github__list_repos",
    "github__list_projects",
    "github__read_project",
];

const ASK: &str = "Get to know the acme repos and let's discuss some of the projects. Also look at the overall plan in the roadmap/project page.";

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    exeat: MockExeat,
    github: MockGithub,
}

async fn env(connected: bool) -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let sock = tmp.path().join("exeat.sock");
    let exeat = start_exeat(&sock, connected).await;
    let github = start_github().await;
    // SAFETY: ENV_LOCK serializes every test in this binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &sock);
        std::env::set_var(
            "PLANLOOP_GITHUB_API_URL",
            github.base.lock().unwrap().clone(),
        );
    }
    Env {
        _tmp: tmp,
        root,
        exeat,
        github,
    }
}

fn assert_no_credentials(github: &MockGithub) {
    let reqs = github.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    assert!(reqs.iter().all(|(_, creds)| !creds), "{reqs:?}");
}

// ---------- a) direct HTTP model turn ----------

#[tokio::test]
async fn http_chat_turn_discovers_connected_github_orgs_repos_and_roadmap() {
    let _g = ENV_LOCK.lock().await;
    let e = env(true).await;
    let (base_url, model) = start_model().await;
    std::fs::write(
        e.root.join("config.yaml"),
        format!("schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: {{ base_url: \"{base_url}\", model: m }}\nconversations:\n  auto_title: false\n"),
    )
    .unwrap();
    model.tool("github__overview", json!({}));
    model.tool("github__list_repos", json!({"owner": "acme"}));
    model.tool("github__list_projects", json!({"owner": "acme"}));
    model.tool(
        "github__read_project",
        json!({"owner": "acme", "number": 1}),
    );
    model.tool(
        "github__read_project",
        json!({"owner": "acme", "number": 9}),
    );
    // An owner that is a path, not a login, never reaches GitHub.
    model.tool(
        "github__list_projects",
        json!({"owner": "../../repos/acme/web"}),
    );
    model.text("acme has web and api. The Roadmap 2027 project has billing v2 in progress.");

    let d = Daemon::start(&e.root).await;
    let (conv, run) = chat(&d, ASK).await;
    assert_eq!(run["state"], "success", "{run}");

    let reqs = model.requests();
    assert_eq!(
        reqs.len(),
        7,
        "one model call per tool call plus the answer"
    );
    // The first request already knows GitHub is connected: tools and the note.
    let first = &reqs[0];
    let names = tool_names(first);
    for f in GITHUB_FUNCS {
        assert!(names.iter().any(|n| n == f), "{f} not offered: {names:?}");
    }
    let sys = system_text(first);
    assert!(
        sys.contains("GitHub is connected as dana (Dana Doe)"),
        "{sys}"
    );
    assert!(sys.contains("acme (2)"), "{sys}");
    assert!(sys.contains("Never ask them to paste"), "{sys}");
    assert!(!sys.contains(SIGN_IN_CODE));
    for r in &reqs {
        assert!(!r.to_string().contains(SIGN_IN_CODE));
    }
    let read_project = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "github__read_project")
        .unwrap();
    assert_eq!(
        read_project["function"]["parameters"]["required"],
        json!(["owner", "number"])
    );

    // The model read the orgs, the repos, the projects and the roadmap's items with Status.
    let results = tool_messages(reqs.last().unwrap());
    assert_eq!(results.len(), 6, "{results:?}");
    let overview: Value = serde_json::from_str(&results[0]).unwrap();
    assert_eq!(overview["account"], "dana");
    assert_eq!(overview["owners"][1]["login"], "acme");
    assert_eq!(overview["public_organizations"], json!(["acme"]));
    assert_eq!(
        overview["repositories"],
        json!(["acme/web", "acme/api", "dana/notes"])
    );
    let repos: Value = serde_json::from_str(&results[1]).unwrap();
    assert_eq!(
        repos["connected_repositories"],
        json!(["acme/web", "acme/api"])
    );
    assert_eq!(repos["public_repositories"][1]["full_name"], "acme/api");
    assert_eq!(
        repos["public_repositories"][1]["description"],
        "Billing and orders API"
    );
    assert!(!results[1].contains("avatar_url"), "{}", results[1]);
    let projects: Value = serde_json::from_str(&results[2]).unwrap();
    assert_eq!(projects["owner_type"], "organization");
    assert_eq!(projects["projects"].as_array().unwrap().len(), 1);
    assert_eq!(projects["projects"][0]["title"], "Roadmap 2027");
    assert_eq!(
        projects["projects"][0]["url"],
        "https://github.com/orgs/acme/projects/1"
    );
    assert_eq!(projects["closed_projects_not_listed"], 1);
    let roadmap: Value = serde_json::from_str(&results[3]).unwrap();
    assert_eq!(roadmap["title"], "Roadmap 2027");
    assert_eq!(roadmap["readme"], "Where acme is heading in 2027.");
    assert_eq!(
        roadmap["fields"][1],
        json!({"name": "Status", "type": "single_select", "options": ["Todo", "In progress", "Done"]})
    );
    // Both pages of items, with their field values.
    assert_eq!(roadmap["item_count"], 3);
    assert_eq!(
        roadmap["items_by_status"],
        json!({"Done": 1, "In progress": 1, "Todo": 1})
    );
    let billing = &roadmap["items"][0];
    assert_eq!(billing["title"], "Ship billing v2");
    assert_eq!(billing["repository"], "acme/api");
    assert_eq!(
        billing["fields"],
        json!({"Status": "In progress", "Target date": "2027-03-31"})
    );
    assert_eq!(roadmap["items"][2]["title"], "Pricing page refresh");
    assert!(roadmap["views"].as_str().unwrap().contains("Status"));
    assert!(!results[3].contains("should not be sent"));
    // A project GitHub won't show: says it may be private, asks for no links and no gh.
    assert!(results[4].contains("may be private"), "{}", results[4]);
    let l = results[4].to_lowercase();
    assert!(!l.contains("gh auth") && !l.contains("paste"), "{l}");
    assert!(
        results[5].contains("is not a GitHub organization"),
        "{}",
        results[5]
    );

    // GitHub saw only public, credential-free reads, and the items asked for the fields.
    assert_no_credentials(&e.github);
    let gh = e.github.requests.lock().unwrap().clone();
    assert!(
        gh.iter()
            .any(|(p, _)| p.starts_with("/orgs/acme/projectsV2/1/items?")
                && p.contains("fields%5B%5D=12")),
        "{gh:?}"
    );
    assert!(gh.iter().all(|(p, _)| !p.contains("..")), "{gh:?}");
    // exeat was asked once for the turn and once per call.
    assert_eq!(*e.exeat.connection_hits.lock().unwrap(), 7);

    // The trace has each GitHub call and its result.
    let (text, events) = trace(&e.root, &conv);
    let calls: Vec<&str> = events
        .iter()
        .filter(|ev| ev["type"] == "tool.call")
        .filter_map(|ev| ev["tool"].as_str())
        .collect();
    assert_eq!(
        calls,
        [
            "github.overview",
            "github.list_repos",
            "github.list_projects",
            "github.read_project",
            "github.read_project",
            "github.list_projects"
        ]
    );
    let oks: Vec<bool> = events
        .iter()
        .filter(|ev| ev["type"] == "tool.result")
        .map(|ev| ev["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(oks, [true, true, true, true, false, false]);
    assert!(text.contains("Roadmap 2027: 3 fields, 3 items"), "{text}");
    assert!(!text.contains(SIGN_IN_CODE));

    d.stop().await;
}

// ---------- b) subscription CLI turn over the MCP bridge ----------

#[tokio::test]
async fn subscription_turn_exposes_github_tools_over_the_mcp_bridge() {
    let _g = ENV_LOCK.lock().await;
    let e = env(true).await;
    std::fs::write(
        e.root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: agent/claude/claude-sonnet-5-5\n  aliases:\n    local/stub: { base_url: \"http://127.0.0.1:1/v1\", model: stub }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let d = Daemon::start(&e.root).await;
    let (conv, run) = chat(&d, ASK).await;
    assert_eq!(run["state"], "success", "{run}");

    // The prompt the CLI got says GitHub is connected and names the bridged tools.
    let reqs = e.exeat.run_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    let prompt = reqs[0]["prompt"].as_str().unwrap();
    assert!(prompt.contains("GitHub is connected as dana"), "{prompt}");
    assert!(prompt.contains("github__list_projects"), "{prompt}");
    assert!(!prompt.contains(SIGN_IN_CODE));

    let answers = e.exeat.bridge.lock().unwrap().clone();
    assert_eq!(answers.len(), 6, "{answers:?}");
    let by_id = |id: i64| {
        answers
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("no answer {id}: {answers:?}"))
            .clone()
    };
    let init = by_id(1);
    let instructions = init["result"]["instructions"].as_str().unwrap_or("");
    assert!(
        instructions.contains("GitHub is connected as dana"),
        "{init}"
    );
    let listed = by_id(2);
    let tools = listed["result"]["tools"].as_array().unwrap();
    for f in GITHUB_FUNCS {
        let t = tools
            .iter()
            .find(|t| t["name"] == f)
            .unwrap_or_else(|| panic!("{f} not listed: {listed}"));
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
    }
    let text = |id: i64| {
        let a = by_id(id);
        assert_eq!(a["result"]["isError"], false, "{a}");
        a["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let overview: Value = serde_json::from_str(&text(3)).unwrap();
    assert_eq!(overview["owners"][1]["login"], "acme");
    assert!(text(4).contains("Billing and orders API"));
    assert!(text(5).contains("Roadmap 2027"));
    let roadmap: Value = serde_json::from_str(&text(6)).unwrap();
    assert_eq!(roadmap["items"][0]["fields"]["Status"], "In progress");
    assert_eq!(roadmap["items_by_status"]["Done"], 1);
    assert_no_credentials(&e.github);

    // The bridged calls are traced like any other tool call.
    let (_, events) = trace(&e.root, &conv);
    let calls: Vec<&str> = events
        .iter()
        .filter(|ev| ev["type"] == "tool.call")
        .filter_map(|ev| ev["tool"].as_str())
        .filter(|t| t.starts_with("github."))
        .collect();
    assert_eq!(
        calls,
        [
            "github.overview",
            "github.list_repos",
            "github.list_projects",
            "github.read_project"
        ]
    );

    d.stop().await;
}

// ---------- c) not connected, or turned off ----------

#[tokio::test]
async fn without_a_connected_github_there_are_no_github_tools_or_note() {
    let _g = ENV_LOCK.lock().await;
    let e = env(false).await;
    let (base_url, model) = start_model().await;
    let write = |extra: &str| {
        std::fs::write(
            e.root.join("config.yaml"),
            format!("schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: {{ base_url: \"{base_url}\", model: m }}\nconversations:\n  auto_title: false\n{extra}"),
        )
        .unwrap();
    };
    write("");
    model.text("I can't see any GitHub here.");
    let d = Daemon::start(&e.root).await;
    let (_, run) = chat(&d, ASK).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = model.requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        tool_names(&reqs[0])
            .iter()
            .all(|n| !n.starts_with("github__")),
        "{:?}",
        tool_names(&reqs[0])
    );
    assert!(!system_text(&reqs[0]).contains("GitHub is connected"));
    assert!(*e.exeat.connection_hits.lock().unwrap() >= 1);

    // Connected, but the tools are turned off: still no tools and no note.
    *e.exeat.connected.lock().unwrap() = true;
    write("tools:\n  approvals:\n    \"github.*\": deny\n");
    model.text("No GitHub tools.");
    let (_, run) = chat(&d, ASK).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = model.requests();
    let last = reqs.last().unwrap();
    assert!(
        tool_names(last).iter().all(|n| !n.starts_with("github__")),
        "{:?}",
        tool_names(last)
    );
    assert!(!system_text(last).contains("GitHub is connected"));

    // Connected, with one tool turned off: the note names only the tools the run has.
    write("tools:\n  approvals:\n    github.read_project: deny\n");
    model.text("Three GitHub tools.");
    let (_, run) = chat(&d, ASK).await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = model.requests();
    let last = reqs.last().unwrap();
    let names = tool_names(last);
    assert!(names.iter().any(|n| n == "github__list_projects"));
    assert!(!names.iter().any(|n| n == "github__read_project"));
    let sys = system_text(last);
    assert!(sys.contains("GitHub is connected as dana"), "{sys}");
    assert!(!sys.contains("github__read_project"), "{sys}");
    assert!(e.github.requests.lock().unwrap().is_empty());

    d.stop().await;
}
