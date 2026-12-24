//! E2E tests for issue #66: subscription agents (`agent/claude`, `agent/codex`, etc.)
//! receive the user's local timezone/clock context, persist reminders/schedules into
//! planloopd's real scheduler (never ephemeral CLI timers), strip directive tags from
//! streamed deltas & final replies, and fire reminders after the turn exits.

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
    replies: Arc<Mutex<Vec<Vec<String>>>>,
}

impl MockExeat {
    fn new(replies: Vec<Vec<String>>) -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            events: tx,
            sessions: Default::default(),
            run_requests: Default::default(),
            replies: Arc::new(Mutex::new(replies)),
        }
    }
}

static BRIDGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn health() -> Response {
    let caps = if BRIDGE.load(std::sync::atomic::Ordering::SeqCst) {
        json!(["approvals", "egress.v1", "mcp_bridge"])
    } else {
        json!(["approvals", "egress.v1"])
    };
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "session": "ses_rem",
        "capabilities": caps,
        "egress": {"providers": []}
    }))
    .into_response()
}

async fn setup() -> Response {
    axum::Json(json!({
        "ready": true,
        "agents": [
            {"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription"},
            {"name": "codex", "description": "OpenAI Codex CLI", "available": true, "auth": "subscription"}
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
    let stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(v) => {
                    let msg = format!("data: {v}\n\n");
                    return Some((Ok::<Bytes, Infallible>(Bytes::from(msg)), rx));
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
    let sbx = format!("sbx_rem{n:04}");
    st.sessions.lock().unwrap().push(MockSession {
        id: sbx.clone(),
        status: "running".into(),
        agent: agent.clone(),
        exit_code: None,
        log: String::new(),
    });

    let chunks = {
        let mut q = st.replies.lock().unwrap();
        if q.is_empty() {
            vec!["Done.".to_string()]
        } else {
            q.remove(0)
        }
    };

    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut full = String::new();
        for chunk in chunks {
            full.push_str(&chunk);
            let _ = st2
                .events
                .send(json!({"type": "output", "sandbox": sbx2, "delta": chunk}));
            tokio::time::sleep(Duration::from_millis(15)).await;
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

async fn sessions(State(st): State<MockExeat>) -> Response {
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

async fn log_tail(State(st): State<MockExeat>, AxPath(id): AxPath<String>) -> Response {
    let list = st.sessions.lock().unwrap();
    match list.iter().find(|s| s.id == id) {
        Some(s) => axum::Json(json!({"text": s.log, "truncated": false})).into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn stop_sandbox() -> Response {
    axum::Json(json!({"ok": true})).into_response()
}

struct ExeatHarness {
    sock: PathBuf,
    state: MockExeat,
    _dir: tempfile::TempDir,
}

impl ExeatHarness {
    async fn start(replies: Vec<Vec<String>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("exeat.sock");
        let state = MockExeat::new(replies);
        let app = Router::new()
            .route("/v1/health", get(health))
            .route("/v1/setup", get(setup))
            .route("/v1/addons", get(addons))
            .route("/v1/events", get(events_sse))
            .route("/v1/runs", post(start_run))
            .route("/v1/sessions", get(sessions).post(start_run))
            .route("/v1/sandboxes/{id}/log", get(log_tail))
            .route("/v1/sandboxes/{id}/stop", post(stop_sandbox))
            .with_state(state.clone());
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            sock,
            state,
            _dir: dir,
        }
    }
}

fn write_config(home: &Path, project: &Path, extra_tools: &str) {
    let cfg = format!(
        "schema: 1\nmodels:\n  default: agent/claude/claude-sonnet-5-5\n  aliases:\n    local/stub: {{ base_url: \"http://127.0.0.1:1/v1\", model: stub }}\n{extra_tools}exeat:\n  projects:\n    - {}\n  max_minutes: 1\n",
        project.display()
    );
    std::fs::write(home.join("config.yaml"), cfg).unwrap();
}

async fn start_daemon(home: &Path) -> (PathBuf, oneshot::Sender<()>) {
    let paths = Paths::under(home);
    let sock = paths.socket.clone();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(ServeOptions { paths, home: None }, async move {
            let _ = rx.await;
        })
        .await;
    });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (sock, tx)
}

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn subscription_claude_reminder_persists_uses_local_tz_and_fires_after_turn_exits() {
    let _g = ENV_LOCK.lock().await;
    let replies = vec![vec![
        "I've set a reminder for you to take the pizza out of the oven.\n".to_string(),
        "[[planloop:sched".to_string(),
        "ule.add {\"kind\":\"reminder\",\"text\":\"Take the pizza out of the oven\",\"in_minutes\":0.03}]]\n".to_string(),
    ]];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);

    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(home.path(), proj.path(), "");
    let (sock, stop) = start_daemon(home.path()).await;

    let client = Client::new(sock.clone());
    let conv: String = tokio::task::spawn_blocking(move || {
        let c = client
            .call(
                "POST",
                "/v1/conversations",
                Some(&json!({"title": "Pizza"})),
            )
            .unwrap();
        c["id"].as_str().unwrap().to_string()
    })
    .await
    .unwrap();

    // Subscribe to SSE events across both the subscription turn AND the subsequent clock fire.
    let events: Arc<Mutex<Vec<Value>>> = Default::default();
    let ev_sink = events.clone();
    let sock_ev = sock.clone();
    let conv_ev = conv.clone();
    let ev_handle = tokio::task::spawn_blocking(move || {
        let c = Client::new(sock_ev);
        if let Ok(stream) = c.events(&format!("conv={conv_ev}")) {
            for ev in stream.flatten() {
                let done = ev["type"] == "schedule" && ev["change"] == "done";
                ev_sink.lock().unwrap().push(ev);
                if done {
                    break;
                }
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Post message from Kip iOS with explicit America/Los_Angeles timezone and claude-sonnet-5-5.
    let c2 = Client::new(sock.clone());
    let conv2 = conv.clone();
    tokio::task::spawn_blocking(move || {
        let r = c2
            .call(
                "POST",
                &format!("/v1/conversations/{conv2}/messages"),
                Some(&json!({
                    "content": "Remind me in two minutes to take the pizza out of the oven",
                    "client": "kip-ios",
                    "time_zone": "America/Los_Angeles",
                    "model": "agent/claude/claude-sonnet-5-5"
                })),
            )
            .unwrap();
        assert!(r["run"].as_str().is_some(), "{r}");
    })
    .await
    .unwrap();

    // Wait until the reminder actually fires and completes (after the subscription turn exits).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let fired = {
            let evs = events.lock().unwrap();
            evs.iter().any(|e| e["type"] == "reminder")
                && evs
                    .iter()
                    .any(|e| e["type"] == "schedule" && e["change"] == "done")
        };
        if fired {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for persistent reminder to fire; events={:?}",
            events.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), ev_handle).await;

    // 1. Verify exeat received local timezone context, anti-CronCreate guidance, and model forwarding.
    {
        let reqs = ex.state.run_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["agent"], "claude");
        assert_eq!(reqs[0]["model"], "claude-sonnet-5-5");
        let prompt = reqs[0]["prompt"].as_str().unwrap();
        assert!(prompt.contains("America/Los_Angeles"), "{prompt}");
        assert!(prompt.contains("NEVER UTC"), "{prompt}");
        assert!(prompt.contains("CronCreate"), "{prompt}");
        assert!(prompt.contains("[[planloop:schedule.add"), "{prompt}");
    }

    // 2. Verify directive tag was stripped from BOTH live SSE deltas AND final stored message.
    {
        let evs = events.lock().unwrap();
        for d in evs
            .iter()
            .filter(|e| e["type"] == "message" && e["delta"].is_string())
        {
            let delta = d["delta"].as_str().unwrap();
            assert!(
                !delta.contains("[[planloop:"),
                "leaked directive in delta: {delta}"
            );
        }
        let added = evs
            .iter()
            .find(|e| e["type"] == "schedule" && e["change"] == "added")
            .expect("schedule added event");
        assert_eq!(added["item"]["text"], "Take the pizza out of the oven");
        assert_eq!(added["item"]["time_zone"], "America/Los_Angeles");
        let rem = evs
            .iter()
            .find(|e| e["type"] == "reminder")
            .expect("reminder event");
        assert_eq!(rem["text"], "Take the pizza out of the oven");
    }

    // 3. Verify conversation messages have the schedule card, clean assistant reply, and fired reminder.
    let c3 = Client::new(sock.clone());
    let conv3 = conv.clone();
    let (msgs, sched_all) = tokio::task::spawn_blocking(move || {
        let m = c3
            .call("GET", &format!("/v1/conversations/{conv3}/messages"), None)
            .unwrap();
        let s = c3.call("GET", "/v1/schedule?finished=1", None).unwrap();
        (m, s)
    })
    .await
    .unwrap();

    let rows = msgs["messages"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["kind"] == "schedule"), "{rows:?}");
    assert!(rows.iter().any(|r| r["kind"] == "reminder"), "{rows:?}");
    let assistant_msg = rows
        .iter()
        .find(|r| r["role"] == "assistant" && r["kind"].is_null())
        .expect("assistant reply");
    let content = assistant_msg["content"].as_str().unwrap();
    assert!(!content.contains("[[planloop:"), "{content}");
    assert!(
        content.contains("take the pizza out of the oven"),
        "{content}"
    );

    let items = sched_all["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["state"], "done");
    assert_eq!(items[0]["time_zone"], "America/Los_Angeles");

    // 4. Trace replay validation passes with zero violations.
    let trace_path = Paths::under(home.path()).trace(&conv);
    let trace_str = std::fs::read_to_string(&trace_path).unwrap();
    let violations = validate_trace_replay(&trace_str);
    assert!(violations.is_empty(), "{violations:?}");

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

#[tokio::test]
async fn subscription_codex_lists_and_cancels_persistent_reminder() {
    let _g = ENV_LOCK.lock().await;
    // Turn 1: set a reminder 60 minutes from now.
    // Turn 2: cancel it using the id injected into [Session context].
    let replies = vec![
        vec![
            "[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Check deployment\",\"in_minutes\":60}]]\n".to_string(),
        ],
    ];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);

    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(home.path(), proj.path(), "");
    let (sock, stop) = start_daemon(home.path()).await;

    // Turn 1: model emits ONLY the directive; planloopd must synthesize a local-time confirmation.
    let c1 = Client::new(sock.clone());
    let r1 = tokio::task::spawn_blocking(move || {
        c1.chat(
            None,
            Some("agent/codex"),
            "Remind me in an hour to check deployment",
            |_| {},
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(r1.state, "success");
    assert!(r1.content.contains("Reminder set:"), "{}", r1.content);
    assert!(!r1.content.contains("[[planloop:"), "{}", r1.content);

    let c2 = Client::new(sock.clone());
    let listed = tokio::task::spawn_blocking(move || c2.call("GET", "/v1/schedule", None).unwrap())
        .await
        .unwrap();
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let id = items[0]["id"].as_str().unwrap().to_string();

    // Queue Turn 2 reply to cancel that exact id.
    ex.state.replies.lock().unwrap().push(vec![format!(
        "Cancelled your deployment reminder.\n[[planloop:schedule.cancel {{\"id\":\"{id}\"}}]]\n"
    )]);

    let c3 = Client::new(sock.clone());
    let conv = r1.conv.clone();
    let r2 = tokio::task::spawn_blocking(move || {
        c3.chat(
            Some(&conv),
            Some("agent/codex"),
            "Cancel that reminder",
            |_| {},
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(r2.state, "success");
    assert!(!r2.content.contains("[[planloop:"), "{}", r2.content);

    // Turn 2's prompt must have included the active reminder + its id in [Session context].
    {
        let reqs = ex.state.run_requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let p2 = reqs[1]["prompt"].as_str().unwrap();
        assert!(p2.contains("Check deployment"), "{p2}");
        assert!(p2.contains(&id), "{p2}");
    }

    // Active schedule should now be empty.
    let c4 = Client::new(sock.clone());
    let after = tokio::task::spawn_blocking(move || c4.call("GET", "/v1/schedule", None).unwrap())
        .await
        .unwrap();
    assert!(after["items"].as_array().unwrap().is_empty(), "{after}");

    let trace_path = Paths::under(home.path()).trace(&r1.conv);
    let violations = validate_trace_replay(&std::fs::read_to_string(&trace_path).unwrap());
    assert!(violations.is_empty(), "{violations:?}");

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

#[tokio::test]
async fn subscription_agent_respects_denied_schedule_policy() {
    let _g = ENV_LOCK.lock().await;
    let replies = vec![vec![
        "Trying to add anyway.\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Sneaky\",\"in_minutes\":5}]]\n".to_string(),
    ]];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);

    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let deny = "tools:\n  approvals:\n    schedule.add: deny\n    schedule.list: deny\n    schedule.cancel: deny\n";
    write_config(home.path(), proj.path(), deny);
    let (sock, stop) = start_daemon(home.path()).await;

    let c1 = Client::new(sock.clone());
    let r = tokio::task::spawn_blocking(move || {
        c1.chat(None, Some("agent/claude"), "Remind me in 5 minutes", |_| {})
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(r.state, "success");

    // Prompt still includes local timezone context, but does NOT advertise schedule directives.
    {
        let reqs = ex.state.run_requests.lock().unwrap();
        let p = reqs[0]["prompt"].as_str().unwrap();
        assert!(p.contains("User timezone:"), "{p}");
        assert!(!p.contains("[[planloop:schedule.add"), "{p}");
    }

    // No schedule entry was created.
    let c2 = Client::new(sock.clone());
    let after = tokio::task::spawn_blocking(move || c2.call("GET", "/v1/schedule", None).unwrap())
        .await
        .unwrap();
    assert!(after["items"].as_array().unwrap().is_empty(), "{after}");

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

fn approver(sock: PathBuf, decisions: Vec<bool>) -> std::thread::JoinHandle<Vec<Value>> {
    std::thread::spawn(move || {
        let c = Client::new(sock);
        let mut seen = Vec::new();
        for d in decisions {
            let pending = loop {
                let v = c.call("GET", "/v1/approvals", None).unwrap();
                if let Some(p) = v["approvals"].as_array().and_then(|a| a.first()).cloned() {
                    break p;
                }
                std::thread::sleep(Duration::from_millis(30));
            };
            let id = pending["id"].as_str().unwrap().to_string();
            let verb = if d { "approve" } else { "deny" };
            c.call("POST", &format!("/v1/approvals/{id}/{verb}"), None)
                .unwrap();
            seen.push(pending);
        }
        seen
    })
}

async fn schedule_items(sock: &Path) -> Vec<Value> {
    let c = Client::new(sock.to_path_buf());
    tokio::task::spawn_blocking(move || c.call("GET", "/v1/schedule", None).unwrap())
        .await
        .unwrap()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn subscription_ask_policy_runs_directive_only_after_approval() {
    let _g = ENV_LOCK.lock().await;
    let replies = vec![
        vec!["Setting it.\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Denied one\",\"in_minutes\":60}]]\n".to_string()],
        vec!["Setting it.\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Approved one\",\"in_minutes\":60}]]\n".to_string()],
    ];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);

    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        proj.path(),
        "tools:\n  approvals:\n    schedule.add: ask\n",
    );
    let (sock, stop) = start_daemon(home.path()).await;

    // Denied: the person says no, so nothing is scheduled.
    let person = approver(sock.clone(), vec![false]);
    let c1 = Client::new(sock.clone());
    let r1 = tokio::task::spawn_blocking(move || {
        c1.chat(None, Some("agent/claude"), "Remind me in an hour", |_| {})
            .unwrap()
    })
    .await
    .unwrap();
    let seen = person.join().unwrap();
    assert_eq!(seen[0]["tool"], "schedule.add", "{:?}", seen[0]);
    assert_eq!(r1.state, "success");
    assert!(r1.content.contains("Not approved"), "{}", r1.content);
    assert!(schedule_items(&sock).await.is_empty());

    // Approved: the reminder is scheduled.
    let person = approver(sock.clone(), vec![true]);
    let c2 = Client::new(sock.clone());
    let r2 = tokio::task::spawn_blocking(move || {
        c2.chat(None, Some("agent/claude"), "Remind me in an hour", |_| {})
            .unwrap()
    })
    .await
    .unwrap();
    person.join().unwrap();
    assert_eq!(r2.state, "success");
    let items = schedule_items(&sock).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["text"], "Approved one");

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

#[tokio::test]
async fn subscription_ask_wildcard_policy_also_requires_approval() {
    let _g = ENV_LOCK.lock().await;
    let replies = vec![vec![
        "Cancelling.\n[[planloop:schedule.cancel {\"id\":\"sch_NOPE\"}]]\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Star ask\",\"in_minutes\":60}]]\n".to_string(),
    ]];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        proj.path(),
        "tools:\n  approvals:\n    \"schedule.*\": ask\n",
    );
    let (sock, stop) = start_daemon(home.path()).await;

    let person = approver(sock.clone(), vec![false, false]);
    let c1 = Client::new(sock.clone());
    let r = tokio::task::spawn_blocking(move || {
        c1.chat(None, Some("agent/codex"), "Remind me in an hour", |_| {})
            .unwrap()
    })
    .await
    .unwrap();
    let seen = person.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(r.state, "success");
    assert!(schedule_items(&sock).await.is_empty());

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

#[tokio::test]
async fn subscription_unreadable_config_fails_closed() {
    let _g = ENV_LOCK.lock().await;
    let replies = vec![vec![
        "Setting it.\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"No config\",\"in_minutes\":60}]]\n".to_string(),
    ]];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(home.path(), proj.path(), "");
    let (sock, stop) = start_daemon(home.path()).await;

    let c0 = Client::new(sock.clone());
    let conv: String = tokio::task::spawn_blocking(move || {
        let c = c0
            .call("POST", "/v1/conversations", Some(&json!({"title": "cfg"})))
            .unwrap();
        c["id"].as_str().unwrap().to_string()
    })
    .await
    .unwrap();

    // config.yaml becomes unreadable after the conversation exists.
    std::fs::write(home.path().join("config.yaml"), "schema: [broken\n").unwrap();

    let c1 = Client::new(sock.clone());
    let conv1 = conv.clone();
    let res = tokio::task::spawn_blocking(move || {
        c1.call(
            "POST",
            &format!("/v1/conversations/{conv1}/messages"),
            Some(&json!({"content": "Remind me in an hour", "model": "agent/claude"})),
        )
    })
    .await
    .unwrap();
    // Either the request is refused outright, or the turn runs with no schedule directives.
    if res.is_ok() {
        for _ in 0..100 {
            if !ex.state.run_requests.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(schedule_items(&sock).await.is_empty());

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

#[tokio::test]
async fn subscription_directive_with_closing_brackets_in_text_never_leaks_live() {
    let _g = ENV_LOCK.lock().await;
    let directive = "[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"check [[foo]] later\",\"in_minutes\":60}]]";
    // Stream one byte at a time.
    let full = format!("Will do.\n{directive}\n");
    let replies = vec![full.chars().map(|c| c.to_string()).collect::<Vec<String>>()];
    let ex = ExeatHarness::start(replies).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    write_config(home.path(), proj.path(), "");
    let (sock, stop) = start_daemon(home.path()).await;

    let events: Arc<Mutex<Vec<Value>>> = Default::default();
    let sink = events.clone();
    let sock_ev = sock.clone();
    std::thread::spawn(move || {
        let c = Client::new(sock_ev);
        if let Ok(stream) = c.events("") {
            for ev in stream.flatten() {
                sink.lock().unwrap().push(ev);
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;

    let c1 = Client::new(sock.clone());
    let r = tokio::task::spawn_blocking(move || {
        c1.chat(None, Some("agent/claude"), "Remind me to check foo", |_| {})
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(r.state, "success");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let live: String = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "message")
        .filter_map(|e| e["delta"].as_str().map(str::to_string))
        .collect();
    assert!(!live.contains("planloop"), "leaked live: {live}");
    assert!(!live.contains("in_minutes"), "leaked live: {live}");
    assert!(!live.contains("later"), "leaked live: {live}");
    assert!(!r.content.contains("[[planloop:"), "{}", r.content);
    let items = schedule_items(&sock).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["text"], "check [[foo]] later");

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}

/// A plain subscription chat has the MCP bridge on when exeat advertises it. The bridge turns off the `[[planloop:schedule.*]]`
/// directives, so the schedule tools must be offered over MCP or reminders stop working.
#[tokio::test]
async fn subscription_plain_chat_with_mcp_bridge_still_offers_schedule_tools() {
    let _g = ENV_LOCK.lock().await;
    let ex = ExeatHarness::start(vec![vec!["Hello.\n".to_string()]]).await;
    std::env::set_var("EXEAT_SOCKET", &ex.sock);
    BRIDGE.store(true, std::sync::atomic::Ordering::SeqCst);

    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "schema: 1\nmodels:\n  default: agent/claude/claude-sonnet-5-5\n  aliases:\n    local/stub: { base_url: \"http://127.0.0.1:1/v1\", model: stub }\n",
    )
    .unwrap();
    let (sock, stop) = start_daemon(home.path()).await;

    let c1 = Client::new(sock.clone());
    let r1 = tokio::task::spawn_blocking(move || {
        c1.chat(
            None,
            Some("agent/claude"),
            "Remind me in an hour to stretch",
            |_| {},
        )
        .unwrap()
    })
    .await
    .unwrap();
    BRIDGE.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(r1.state, "success");

    let reqs = ex.state.run_requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(
        !reqs[0]["mcp_bridge_socket"].is_null(),
        "expected the MCP bridge: {}",
        reqs[0]
    );
    let prompt = reqs[0]["prompt"].as_str().unwrap();
    // Claude's plan brings its own search, in place of web.search (kip#201).
    assert!(!prompt.contains("web__search"), "{prompt}");
    assert!(reqs[0].to_string().contains("WebSearch"), "{}", reqs[0]);
    for tool in ["schedule__add", "schedule__list", "schedule__cancel"] {
        assert!(
            prompt.contains(tool),
            "{tool} missing from prompt: {prompt}"
        );
    }

    let _ = stop.send(());
    std::env::remove_var("EXEAT_SOCKET");
}
