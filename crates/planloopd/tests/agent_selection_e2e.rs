//! End-to-end: Kip offers and runs exactly the harness, agent and subscription chosen
//! (planloop#127).
//!
//! A fake exeat stands in for the real one, so this runs in CI with no containers and no
//! sign-ins. For each of the four subscription agents a person may use (Claude Code, Codex,
//! Grok Build, Antigravity) it checks, signed in / signed out / expired / not added:
//! - what the model picker (`GET /v1/models`) offers, and that a signed-out one is still
//!   listed with a plain-words reason so Kip can offer Sign In;
//! - that an explicit pick runs that agent and that model, and nothing else;
//! - that a pick which can't run is refused in plain words, never with a container error;
//! - which coding agent is the default when nobody picks one;
//! - that agents and models nobody listed are never offered as subscriptions.
//!
//! The real-Mac version of this, with real sign-ins, is `docs/agent-selection-check.md`.

use std::collections::BTreeMap;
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

/// The subscription agents a person may sign in to, and nothing else (Todd: "Not for models
/// we didn't list").
const ALLOWED: &[&str] = &["claude", "codex", "grok", "agy"];

/// The coding agent used when nobody picks one. Todd, Dec 19: "Claude Code should definitely
/// be the default now, unless the user picks something else" (planloop#59). If that rule
/// changes, change it here and in `tools::DEFAULT_EXEAT_AGENT`.
const EXPECTED_DEFAULT_CODING_AGENT: &str = "claude";

fn display(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "grok" => "Grok Build",
        "agy" => "Antigravity",
        _ => "?",
    }
}

/// One agent on the fake Mac.
#[derive(Clone, Copy, Default, Debug)]
struct AgentState {
    /// A sign-in is saved for it.
    signed_in: bool,
    /// Its image is on the Mac (`installed` in `/v1/addons`).
    installed: bool,
    /// The saved sign-in no longer works: runs fail with the CLI's own login error.
    expired: bool,
}

/// A run on the fake Mac: id, agent, exit code once it ends, and its log.
type FakeSession = (String, String, Option<i64>, String);

#[derive(Clone)]
struct FakeExeat {
    agents: Arc<Mutex<BTreeMap<&'static str, AgentState>>>,
    /// Every run planloop started: the request body.
    started: Arc<Mutex<Vec<Value>>>,
    /// The container engine refuses the next start with its own error text.
    refuse_start_raw: Arc<Mutex<Option<String>>>,
    sessions: Arc<Mutex<Vec<FakeSession>>>,
    events: broadcast::Sender<Value>,
}

impl FakeExeat {
    fn new() -> Self {
        Self {
            agents: Default::default(),
            started: Default::default(),
            refuse_start_raw: Default::default(),
            sessions: Default::default(),
            events: broadcast::channel(64).0,
        }
    }
    /// Sets every agent at once: unlisted agents are signed out but added.
    fn set(&self, states: &[(&'static str, AgentState)]) {
        let mut map = self.agents.lock().unwrap();
        map.clear();
        for a in ALLOWED {
            map.insert(
                a,
                AgentState {
                    installed: true,
                    ..Default::default()
                },
            );
        }
        for (a, s) in states {
            map.insert(a, *s);
        }
        self.started.lock().unwrap().clear();
        *self.refuse_start_raw.lock().unwrap() = None;
    }
    fn started_agents(&self) -> Vec<String> {
        self.started
            .lock()
            .unwrap()
            .iter()
            .map(|b| b["agent"].as_str().unwrap_or("").to_string())
            .collect()
    }
}

const READY: AgentState = AgentState {
    signed_in: true,
    installed: true,
    expired: false,
};

async fn health() -> Response {
    axum::Json(json!({
        "ok": true, "name": "exeat", "session": "ses_sel",
        "capabilities": ["approvals", "egress.v1"],
        "egress": {"providers": []}
    }))
    .into_response()
}

/// `GET /v1/setup` the way exeat reports it: `subscription_signed_in` for claude, codex and
/// agy (the account sign-ins exeat runs), and `auth` for Grok Build's own account sign-in.
async fn setup(State(st): State<FakeExeat>) -> Response {
    let map = st.agents.lock().unwrap().clone();
    let mut rows = Vec::new();
    for (name, s) in &map {
        let mut row = json!({
            "name": name, "description": display(name), "available": true,
            "auth": if s.signed_in { "subscription" } else { "none" },
        });
        if *name != "grok" {
            row["subscription_signed_in"] = json!(s.signed_in);
        }
        rows.push(row);
    }
    rows.push(json!({"name": "ollama", "available": true, "auth": "not-needed"}));
    axum::Json(json!({"ready": true, "agents": rows, "subscription_login": true})).into_response()
}

/// `GET /v1/addons`: exeat's own agents (Grok Build marked default, as exeat does) and one
/// add-on that is signed in but was never listed as a subscription (OpenCode).
async fn addons(State(st): State<FakeExeat>) -> Response {
    let map = st.agents.lock().unwrap().clone();
    let mut rows = Vec::new();
    for (name, s) in &map {
        let mut row = json!({
            "name": name, "title": display(name), "description": display(name),
            "image": format!("exeat-{name}:local"),
            "installed": s.installed, "active": true,
            "signed_in": s.signed_in, "default": *name == "grok",
        });
        if *name != "grok" {
            row["subscription_signed_in"] = json!(s.signed_in);
        }
        rows.push(row);
    }
    axum::Json(json!({
        "agents": rows,
        "addons": [{"name": "opencode", "title": "OpenCode", "installed": true, "signed_in": true}]
    }))
    .into_response()
}

async fn events_sse(State(st): State<FakeExeat>) -> Response {
    let rx = st.events.subscribe();
    let s = stream::unfold(rx, |mut rx| async move {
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
        .body(Body::from_stream(s))
        .unwrap()
}

/// Starts a run the way exeat would for this agent's state on the fake Mac.
async fn start(State(st): State<FakeExeat>, axum::Json(body): axum::Json<Value>) -> Response {
    st.started.lock().unwrap().push(body.clone());
    let agent = body["agent"].as_str().unwrap_or("").to_string();
    let state = st
        .agents
        .lock()
        .unwrap()
        .get(agent.as_str())
        .copied()
        .unwrap_or_default();
    if let Some(raw) = st.refuse_start_raw.lock().unwrap().take() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": raw})),
        )
            .into_response();
    }
    if !state.installed {
        let raw = format!(
            "docker: Error response from daemon: pull access denied for exeat-{agent}, repository does not exist or may require 'docker login'"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": raw})),
        )
            .into_response();
    }
    let n = st.sessions.lock().unwrap().len() + 1;
    let sbx = format!("sbx_sel{n:04}");
    let model = body["model"].as_str().unwrap_or("default").to_string();
    let (exit, log) = if !state.signed_in || state.expired {
        (1, "Invalid API key · Please run /login".to_string())
    } else {
        (0, format!("Reply from {agent} running {model}."))
    };
    st.sessions
        .lock()
        .unwrap()
        .push((sbx.clone(), agent.clone(), None, String::new()));
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = st2
            .events
            .send(json!({"type": "output", "sandbox": sbx2, "delta": log}));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mut list = st2.sessions.lock().unwrap();
        if let Some(s) = list.iter_mut().find(|s| s.0 == sbx2) {
            s.2 = Some(exit);
            s.3 = log;
        }
    });
    axum::Json(json!({"id": sbx, "status": "running"})).into_response()
}

async fn list_sessions(State(st): State<FakeExeat>) -> Response {
    let rows: Vec<Value> = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(|(id, agent, exit, log)| {
            json!({
                "id": id, "agent": agent, "exit_code": exit, "last_line": log,
                "status": if exit.is_some() { "exited" } else { "running" },
            })
        })
        .collect();
    axum::Json(json!({"sessions": rows})).into_response()
}

async fn session_log(State(st): State<FakeExeat>, AxPath(id): AxPath<String>) -> Response {
    let text = st
        .sessions
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.0 == id)
        .map(|s| s.3.clone())
        .unwrap_or_default();
    (StatusCode::OK, text).into_response()
}

async fn ok() -> Response {
    axum::Json(json!({"ok": true})).into_response()
}

async fn start_fake_exeat(sock: &Path) -> FakeExeat {
    let st = FakeExeat::new();
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/setup", get(setup))
        .route("/v1/addons", get(addons))
        .route("/v1/events", get(events_sse))
        .route("/v1/runs", post(start))
        .route("/v1/sessions", get(list_sessions).post(start))
        .route("/v1/sessions/{id}/log", get(session_log))
        .route("/v1/sessions/{id}/stop", post(ok))
        .route("/v1/approvals/{id}/approve", post(ok))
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
    /// A fresh planloopd in `root`, so nothing cached from an earlier state carries over.
    async fn start(root: &Path) -> Daemon {
        let cfg = "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: coder }\n";
        if !root.join("config.yaml").exists() {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("config.yaml"), cfg).unwrap();
        }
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
    async fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let sock = self.socket.clone();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            Client::new(sock)
                .call(method, &path, body.as_ref())
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap()
    }
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), &mut self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    async fn models(&self) -> Value {
        self.call("GET", "/v1/models", None).await.unwrap()
    }
    async fn new_conv(&self) -> String {
        self.call("POST", "/v1/conversations", Some(json!({})))
            .await
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }
    /// Sends a message and waits for its run to end. `Err` is a refusal at send time.
    async fn send(&self, conv: &str, content: &str) -> Result<Value, String> {
        let sent = self
            .call(
                "POST",
                &format!("/v1/conversations/{conv}/messages"),
                Some(json!({"content": content})),
            )
            .await?;
        let run = sent["run"].as_str().unwrap().to_string();
        for _ in 0..500 {
            let r = self
                .call("GET", &format!("/v1/runs/{run}"), None)
                .await
                .unwrap();
            let st = r["state"].as_str().unwrap_or("");
            if st != "running" && st != "queued" {
                return Ok(r);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        panic!("run {run} did not finish");
    }
}

fn rows(models: &Value) -> Vec<Value> {
    models["aliases"].as_array().unwrap().clone()
}

fn subscription_rows(models: &Value, agent: &str) -> Vec<Value> {
    rows(models)
        .into_iter()
        .filter(|r| r["kind"] == "subscription" && r["agent"] == agent)
        .collect()
}

/// Words a person should never see about picking an agent: building blocks, commands and
/// container errors.
fn assert_plain(text: &str, ctx: &str) {
    let lower = text.to_ascii_lowercase();
    for bad in [
        "exeat login",
        "docker",
        "pull access",
        "repository does not exist",
        "please run /login",
    ] {
        assert!(!lower.contains(bad), "{ctx}: `{bad}` in {text:?}");
    }
}

#[tokio::test]
async fn kip_offers_and_runs_exactly_the_agent_and_subscription_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let exeat_sock = dir.path().join("exeat.sock");
    let ex = start_fake_exeat(&exeat_sock).await;
    // SAFETY: the only test in this binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }

    // ── 1. Nothing signed in (a fresh test copy of Kip) ─────────────────────────────────
    ex.set(&[]);
    let root = dir.path().join("fresh");
    let d = Daemon::start(&root).await;
    let m = d.models().await;
    for agent in ALLOWED {
        let r = subscription_rows(&m, agent);
        assert_eq!(
            r.len(),
            1,
            "signed-out {agent}: one row so Kip can offer Sign In: {r:?}"
        );
        let row = &r[0];
        assert_eq!(row["alias"], format!("agent/{agent}"));
        assert_eq!(row["available"], false, "{row}");
        assert_eq!(row["needs"], "sign_in", "{row}");
        assert_eq!(row["group"], display(agent), "{row}");
        let why = row["why"].as_str().unwrap();
        assert!(
            why.contains(display(agent)) && why.contains("Sign in"),
            "{why}"
        );
        assert_plain(why, "signed-out reason");
    }
    let summary = m["subscription_agents"].as_array().unwrap();
    assert_eq!(summary.len(), 4, "{summary:?}");
    assert!(
        summary.iter().all(|s| s["available"] == false),
        "{summary:?}"
    );
    // Nothing nobody listed is offered as a subscription: no OpenCode, no local model.
    assert!(
        rows(&m)
            .iter()
            .filter(|r| r["kind"] == "subscription")
            .all(|r| ALLOWED.contains(&r["agent"].as_str().unwrap_or(""))),
        "{m}"
    );
    // A signed-out agent can't be picked, and saying so names it.
    let e = d
        .call(
            "PUT",
            "/v1/models/default",
            Some(json!({"alias": "agent/agy"})),
        )
        .await
        .unwrap_err();
    assert!(
        e.contains("agent/agy") && e.contains("not signed in"),
        "{e}"
    );
    // An agent that isn't a subscription at all can't be picked either.
    assert!(d
        .call(
            "PUT",
            "/v1/models/default",
            Some(json!({"alias": "agent/opencode"}))
        )
        .await
        .is_err());
    // The coding agent used when nobody picks one.
    let ca = d.call("GET", "/v1/coding-agents", None).await.unwrap();
    assert_eq!(ca["default"], EXPECTED_DEFAULT_CODING_AGENT, "{ca}");
    let ids: Vec<&str> = ca["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    for agent in ALLOWED {
        assert!(
            ids.contains(agent),
            "{agent} in the coding agents list: {ids:?}"
        );
    }
    assert!(
        ex.started_agents().is_empty(),
        "nothing ran: {:?}",
        ex.started_agents()
    );
    d.stop().await;

    // ── 2. Each agent alone signed in: offered, and an explicit pick runs exactly it ────
    for agent in ALLOWED {
        ex.set(&[(agent, READY)]);
        let root = dir.path().join(format!("only-{agent}"));
        let d = Daemon::start(&root).await;
        let m = d.models().await;
        let ready: Vec<Value> = subscription_rows(&m, agent)
            .into_iter()
            .filter(|r| r["available"] == true)
            .collect();
        assert!(!ready.is_empty(), "signed-in {agent} offered: {m}");
        for other in ALLOWED.iter().filter(|o| *o != agent) {
            assert!(
                subscription_rows(&m, other)
                    .iter()
                    .all(|r| r["available"] == false),
                "signed-out {other} not offered as ready while only {agent} is signed in"
            );
        }
        // Pick the agent's own model when it lists models, as Kip's picker does.
        let pick = ready
            .iter()
            .find(|r| r["alias"].as_str().unwrap().matches('/').count() == 2)
            .unwrap_or(&ready[0])
            .clone();
        let alias = pick["alias"].as_str().unwrap().to_string();
        let model_id = alias.splitn(3, '/').nth(2).map(str::to_string);
        let conv = d.new_conv().await;
        d.call(
            "PUT",
            &format!("/v1/conversations/{conv}/model"),
            Some(json!({"alias": alias})),
        )
        .await
        .unwrap_or_else(|e| panic!("pick {alias}: {e}"));
        let run = d.send(&conv, "Say hello").await.unwrap();
        assert_eq!(run["state"], "success", "{agent}: {run}");
        assert_eq!(run["alias"], alias, "{run}");
        let started = ex.started.lock().unwrap().clone();
        assert_eq!(started.len(), 1, "{agent}: exactly one run: {started:?}");
        assert_eq!(started[0]["agent"], *agent, "{started:?}");
        match &model_id {
            Some(mid) => assert_eq!(started[0]["model"], mid.as_str(), "{started:?}"),
            // A bare pick runs the CLI's own default (agy's chat turns name their default).
            None if *agent == "agy" => assert!(started[0]["model"].is_string()),
            None => assert!(started[0]["model"].is_null(), "{started:?}"),
        }
        d.stop().await;
    }

    // ── 3. Signed in but the agent isn't on the Mac: offered as "add it", never started ─
    ex.set(&[
        ("claude", READY),
        (
            "codex",
            AgentState {
                signed_in: true,
                installed: false,
                expired: false,
            },
        ),
    ]);
    let root = dir.path().join("codex-not-added");
    let d = Daemon::start(&root).await;
    let m = d.models().await;
    let codex = subscription_rows(&m, "codex");
    assert_eq!(codex.len(), 1, "{codex:?}");
    assert_eq!(codex[0]["available"], false);
    assert_eq!(codex[0]["needs"], "add");
    assert_plain(codex[0]["why"].as_str().unwrap(), "not-added reason");
    assert!(d
        .call(
            "PUT",
            "/v1/models/default",
            Some(json!({"alias": "agent/codex/gpt-6.2-astra"}))
        )
        .await
        .is_err());
    assert!(ex.started_agents().is_empty());
    d.stop().await;

    // ── 4. A pick that fails to start: plain words, never the container engine's error ──
    ex.set(&[("claude", READY)]);
    *ex.refuse_start_raw.lock().unwrap() =
        Some("docker: Error response from daemon: No such image: exeat-claude:local".into());
    let root = dir.path().join("start-refused");
    let d = Daemon::start(&root).await;
    let conv = d.new_conv().await;
    d.call(
        "PUT",
        &format!("/v1/conversations/{conv}/model"),
        Some(json!({"alias": "agent/claude/claude-sonnet-5-5"})),
    )
    .await
    .unwrap();
    let run = d.send(&conv, "Say hello").await.unwrap();
    assert_eq!(run["state"], "error", "{run}");
    let err = run["error"].as_str().unwrap_or("");
    assert!(
        err.contains("Claude Code") && err.contains("isn't added"),
        "{err}"
    );
    assert_plain(err, "start refusal");
    d.stop().await;

    // ── 5. Expired sign-in: the run asks for a new sign-in (Kip's Sign In card) ─────────
    ex.set(&[(
        "claude",
        AgentState {
            signed_in: true,
            installed: true,
            expired: true,
        },
    )]);
    let root = dir.path().join("expired");
    let d = Daemon::start(&root).await;
    let conv = d.new_conv().await;
    d.call(
        "PUT",
        &format!("/v1/conversations/{conv}/model"),
        Some(json!({"alias": "agent/claude/claude-sonnet-5-5"})),
    )
    .await
    .unwrap();
    let run = d.send(&conv, "Say hello").await.unwrap();
    assert_eq!(run["state"], "error", "{run}");
    let err = run["error"].as_str().unwrap_or("");
    // These words are what Kip's SubscriptionSignInRequirement looks for.
    assert!(
        err.contains("subscription agent `agent/claude` is not signed in"),
        "{err}"
    );
    assert_plain(err, "expired sign-in");
    assert_eq!(
        ex.started_agents(),
        ["claude"],
        "no other agent ran instead"
    );
    d.stop().await;

    // ── 6. A saved default whose sign-in is gone: shown as unavailable, never swapped ────
    ex.set(&[("claude", READY), ("grok", READY)]);
    let root = dir.path().join("default-signed-out");
    let d = Daemon::start(&root).await;
    d.call(
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": "agent/claude/claude-opus-5-5"})),
    )
    .await
    .unwrap();
    d.stop().await;
    ex.set(&[("grok", READY)]);
    let d = Daemon::start(&root).await;
    let m = d.models().await;
    assert_eq!(
        m["default"], "agent/claude/claude-opus-5-5",
        "the person's pick is kept"
    );
    let def = rows(&m)
        .into_iter()
        .find(|r| r["alias"] == "agent/claude/claude-opus-5-5")
        .expect("the saved default is still listed");
    assert_eq!(def["available"], false, "{def}");
    let conv = d.new_conv().await;
    let outcome = d.send(&conv, "Say hello").await;
    let err = match outcome {
        Err(e) => e,
        Ok(run) => {
            assert_eq!(run["state"], "error", "{run}");
            run["error"].as_str().unwrap_or("").to_string()
        }
    };
    assert!(
        err.contains("agent/claude") && err.contains("not signed in"),
        "{err}"
    );
    assert!(
        ex.started_agents().is_empty(),
        "never silently swapped to another agent: {:?}",
        ex.started_agents()
    );
    d.stop().await;
}
