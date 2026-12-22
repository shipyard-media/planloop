//! E2E tests for per-model subscription aliases (`agent/<cli>/<model_id>`): listing in
//! GET /v1/models with `group` labels, selection as default / per-conversation / per-message,
//! `"model"` forwarding to exeat's POST /v1/runs, bare `agent/<cli>` backward compatibility,
//! 409 for agents that aren't signed in, config.yaml precedence, and `:batch` / `:tee` filtering.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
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
struct MockExeat {
    events: broadcast::Sender<Value>,
    sessions: Arc<Mutex<Vec<(String, String)>>>,
    run_requests: Arc<Mutex<Vec<Value>>>,
}

async fn health() -> Response {
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "capabilities": ["approvals", "egress.v1"],
        "egress": {"providers": ["anthropic", "openrouter"]}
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
            // agy reports its own model list, which planloop prefers over the curated one.
            {"name": "agy", "description": "Antigravity", "available": true, "auth": "subscription",
             "models": [{"id": "gemini-4-neon-high", "name": "Gemini Neon (High)", "default": true}, "gemini-4-carbon-low"]}
        ]
    }))
    .into_response()
}

async fn addons() -> Response {
    axum::Json(json!({"agents": [], "addons": []})).into_response()
}

async fn egress_models(axum::extract::Path(provider): axum::extract::Path<String>) -> Response {
    let data = match provider.as_str() {
        "anthropic" => vec![
            json!({"id": "claude-opus-5-5"}),
            json!({"id": "claude-sonnet-5.5:batch"}),
            json!({"id": "claude-opus-4-5-20251101"}),
        ],
        _ => vec![
            json!({"id": "anthropic/claude-sonnet-5.5"}),
            json!({"id": "deepseek/deepseek-v4.1-flash-1214:tee"}),
            json!({"id": "x-ai/grok-4.7:batch"}),
            json!({"id": "x-ai/grok-4.7"}),
        ],
    };
    let _ = HeaderMap::new();
    axum::Json(json!({"data": data})).into_response()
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
    let n = st.run_requests.lock().unwrap().len();
    let sbx = format!("sbx_model{n:04}");
    st.sessions
        .lock()
        .unwrap()
        .push((sbx.clone(), "running".into()));
    let st2 = st.clone();
    let sbx2 = sbx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = st2
            .events
            .send(json!({"type": "output", "sandbox": sbx2, "delta": "done"}));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut list = st2.sessions.lock().unwrap();
        if let Some(s) = list.iter_mut().find(|s| s.0 == sbx2) {
            s.1 = "exited".into();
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
        .map(|(id, status)| {
            json!({"id": id, "status": status, "exit_code": if status == "exited" { json!(0) } else { Value::Null }, "last_line": "done"})
        })
        .collect();
    axum::Json(json!({"sessions": rows})).into_response()
}

async fn session_log() -> Response {
    (StatusCode::OK, "done").into_response()
}

async fn ok() -> Response {
    axum::Json(json!({"ok": true})).into_response()
}

/// Both tests set the process-wide `EXEAT_SOCKET`, so they run one at a time.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start_mock_exeat(sock: &Path) -> MockExeat {
    let (tx, _) = broadcast::channel(64);
    let st = MockExeat {
        events: tx,
        sessions: Default::default(),
        run_requests: Default::default(),
    };
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/setup", get(setup))
        .route("/v1/addons", get(addons))
        .route("/v1/egress/{provider}/v1/models", get(egress_models))
        .route("/v1/events", get(events_sse))
        .route("/v1/runs", post(start_run))
        .route("/v1/sessions", get(list_sessions).post(start_run))
        .route("/v1/sessions/{id}/log", get(session_log))
        .route("/v1/sessions/{id}/stop", post(ok))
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

async fn call(
    sock: &Path,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, (u16, String)> {
    let sock = sock.to_path_buf();
    let (method, path) = (method.to_string(), path.to_string());
    tokio::task::spawn_blocking(move || {
        Client::new(sock)
            .request(&method, &path, body.as_ref())
            .map(|(status, v)| {
                if (200..300).contains(&status) {
                    Ok(v)
                } else {
                    Err((status, v.to_string()))
                }
            })
            .unwrap_or_else(|e| Err((0, e.to_string())))
    })
    .await
    .unwrap()
}

async fn send_and_wait(sock: &Path, conv: &str, body: Value) -> Value {
    let run = call(
        sock,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(body),
    )
    .await
    .expect("message accepted")["run"]
        .as_str()
        .unwrap()
        .to_string();
    for _ in 0..400 {
        let r = call(sock, "GET", &format!("/v1/runs/{run}"), None)
            .await
            .unwrap();
        let st = r["state"].as_str().unwrap_or("");
        if st != "running" && st != "queued" {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("run {run} did not finish");
}

#[tokio::test]
async fn per_subscription_models_listing_selection_and_forwarding_e2e() {
    let _guard = ENV_LOCK.lock().await;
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
    frontier/claude: { via: exeat, provider: anthropic, model: claude-opus-5-5 }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;
    let s = d.socket.clone();

    // 1. Listing: concrete per-model rows, groups on every row, no bare rows unless default.
    let m = call(&s, "GET", "/v1/models", None).await.unwrap();
    let aliases = m["aliases"].as_array().unwrap().clone();
    let find = |id: &str| aliases.iter().find(|a| a["alias"] == id).cloned();
    for row in &aliases {
        assert!(row["group"].is_string(), "row without group: {row}");
        assert_eq!(row["group"], row["provider_name"], "{row}");
        assert!(row["provider"].is_string(), "row without provider: {row}");
    }
    let local = find("local/qwen3").unwrap();
    assert_eq!(local["group"], "On This Mac");
    assert_eq!(local["provider"], "local");
    let api = find("frontier/claude").unwrap();
    assert_eq!(api["group"], "Anthropic");

    for bare in ["agent/claude", "agent/codex", "agent/agy"] {
        assert!(find(bare).is_none(), "{bare} listed although not default");
    }
    // Unsigned grok is one unavailable row asking for a sign-in (planloop#127).
    assert!(
        aliases
            .iter()
            .filter(|a| a["agent"] == "grok")
            .all(|a| a["alias"] == "agent/grok" && a["available"] == false),
        "unsigned grok"
    );

    let opus = find("agent/claude/claude-opus-5-5").expect("opus row");
    assert_eq!(opus["kind"], "subscription");
    assert_eq!(opus["source"], "subscription");
    assert_eq!(opus["group"], "Claude Code");
    assert_eq!(opus["agent"], "claude");
    assert_eq!(opus["model"], "claude-opus-5-5");
    assert_eq!(opus["name"], "Claude Opus 5.5");
    assert_eq!(opus["agent_default"], true);
    assert_eq!(opus["available"], true);
    let sonnet = find("agent/claude/claude-sonnet-5-5").expect("sonnet row");
    assert_eq!(sonnet["agent_default"], false);
    assert!(find("agent/claude/claude-haiku-5-5").is_some());
    assert!(find("agent/claude/claude-fable-5-2").is_some());

    let astra = find("agent/codex/gpt-6.2-astra").expect("codex astra row");
    assert_eq!(astra["group"], "Codex");
    assert_eq!(astra["agent_default"], true);
    assert!(find("agent/codex/gpt-6.3-astra").is_some());

    // agy's list comes from exeat's setup.
    let neon = find("agent/agy/gemini-4-neon-high").expect("agy model from exeat");
    assert_eq!(neon["group"], "Antigravity");
    assert_eq!(neon["name"], "Gemini Neon (High)");
    assert_eq!(neon["agent_default"], true);
    assert!(find("agent/agy/gemini-4-carbon-low").is_some());
    assert!(
        find("agent/agy/gemini-4-neon-low").is_none(),
        "exeat's list replaces the curated one"
    );

    let subs = m["subscription_agents"].as_array().unwrap();
    // Every subscription is summarised; the signed-out one (grok) is unavailable.
    assert_eq!(subs.len(), 4);
    assert_eq!(subs.iter().filter(|a| a["available"] == true).count(), 3);
    let claude_sa = subs.iter().find(|a| a["agent"] == "claude").unwrap();
    assert_eq!(claude_sa["alias"], "agent/claude");
    assert_eq!(claude_sa["group"], "Claude Code");
    assert_eq!(claude_sa["provider_name"], "Claude Code");
    assert_eq!(claude_sa["available"], true);
    let models = claude_sa["models"].as_array().unwrap();
    assert_eq!(models[0]["alias"], "agent/claude/claude-opus-5-5");
    assert_eq!(models[0]["model"], "claude-opus-5-5");
    assert_eq!(models[0]["agent_default"], true);
    assert!(models[0]["name"].is_string());

    // 2. `:batch` / `:tee` variants are filtered from discovered lists and raw egress lists.
    assert!(find("anthropic/claude-sonnet-5.5:batch").is_none());
    assert!(find("openrouter/deepseek/deepseek-v4.1-flash-1214:tee").is_none());
    assert!(find("openrouter/x-ai/grok-4.7:batch").is_none());
    let grok = find("openrouter/x-ai/grok-4.7").expect("grok-4.7 discovered");
    assert_eq!(grok["group"], "OpenRouter");
    let old = find("anthropic/claude-opus-4-5-20251101").expect("dated snapshot still listed");
    assert_eq!(old["legacy"], true);
    for p in ["anthropic", "openrouter"] {
        for id in m["egress"]["models"][p]["models"].as_array().unwrap() {
            let id = id.as_str().unwrap();
            assert!(!id.ends_with(":batch") && !id.ends_with(":tee"), "{id}");
        }
    }

    // 3. Selecting per-model aliases works on default, conversation and message.
    let set = call(
        &s,
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": "agent/claude/claude-sonnet-5-5"})),
    )
    .await
    .unwrap();
    assert_eq!(set["default"], "agent/claude/claude-sonnet-5-5");
    let conv = call(&s, "POST", "/v1/conversations", Some(json!({})))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = send_and_wait(&s, &conv, json!({"content": "hello"})).await;
    assert_eq!(r["state"], "success", "{r}");
    assert_eq!(r["alias"], "agent/claude/claude-sonnet-5-5");
    {
        let reqs = ex.run_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last["agent"], "claude");
        assert_eq!(last["model"], "claude-sonnet-5-5", "{last}");
    }

    // Per-message alias with a codex model.
    let r = send_and_wait(
        &s,
        &conv,
        json!({"content": "hi", "alias": "agent/codex/gpt-6.3-astra"}),
    )
    .await;
    assert_eq!(r["state"], "success", "{r}");
    {
        let reqs = ex.run_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last["agent"], "codex");
        assert_eq!(last["model"], "gpt-6.3-astra", "{last}");
    }

    // Per-conversation override to an agy model from exeat's list.
    call(
        &s,
        "PUT",
        &format!("/v1/conversations/{conv}/model"),
        Some(json!({"alias": "agent/agy/gemini-4-carbon-low"})),
    )
    .await
    .unwrap();
    let r = send_and_wait(&s, &conv, json!({"content": "hi"})).await;
    assert_eq!(r["state"], "success", "{r}");
    {
        let reqs = ex.run_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last["agent"], "agy");
        assert_eq!(last["model"], "gemini-4-carbon-low", "{last}");
    }

    // 4. Bare `agent/claude` stays backward compatible and sends no `model`.
    call(
        &s,
        "PUT",
        &format!("/v1/conversations/{conv}/model"),
        Some(json!({"alias": "agent/claude"})),
    )
    .await
    .unwrap();
    let r = send_and_wait(&s, &conv, json!({"content": "hi"})).await;
    assert_eq!(r["state"], "success", "{r}");
    assert_eq!(r["alias"], "agent/claude");
    {
        let reqs = ex.run_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last["agent"], "claude");
        assert!(last.get("model").is_none(), "bare alias sent model: {last}");
    }
    let set = call(
        &s,
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": "agent/claude"})),
    )
    .await
    .unwrap();
    assert_eq!(set["default"], "agent/claude");
    let m = call(&s, "GET", "/v1/models", None).await.unwrap();
    let bare = m["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "agent/claude")
        .cloned()
        .expect("bare row listed while default");
    assert_eq!(bare["default"], true);
    assert_eq!(bare["group"], "Claude Code");

    // 5. Unsigned / unavailable agents: 409 for bare and per-model aliases.
    for bad in ["agent/grok", "agent/grok/grok-4.7"] {
        for (method, path) in [
            ("PUT", "/v1/models/default".to_string()),
            ("PUT", format!("/v1/conversations/{conv}/model")),
        ] {
            let e = call(&s, method, &path, Some(json!({"alias": bad})))
                .await
                .unwrap_err();
            assert_eq!(e.0, 409, "{bad} on {path}: {e:?}");
        }
        let e = call(
            &s,
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(json!({"content": "hi", "alias": bad})),
        )
        .await
        .unwrap_err();
        assert_eq!(e.0, 409, "{bad} on message: {e:?}");
    }
    // Malformed per-model alias is not a subscription alias.
    let e = call(
        &s,
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": "agent/claude/-rf"})),
    )
    .await
    .unwrap_err();
    assert_eq!(e.0, 400, "{e:?}");

    d.stop().await;
}

#[tokio::test]
async fn config_alias_precedence_and_saved_batch_variant_still_listed() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let _ex = start_mock_exeat(&exeat_sock).await;
    // SAFETY: single test in its own integration test binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    // config.yaml defines agent/claude/claude-sonnet-5-5 itself: it wins over the subscription row.
    let cfg = r#"schema: 1
models:
  default: local/qwen3
  aliases:
    local/qwen3: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
    agent/claude/claude-sonnet-5-5: { base_url: "http://127.0.0.1:11434/v1", model: local-sonnet }
    frontier/claude: { via: exeat, provider: anthropic, model: claude-opus-5-5 }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;
    let s = d.socket.clone();

    let m = call(&s, "GET", "/v1/models", None).await.unwrap();
    let rows: Vec<&Value> = m["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["alias"] == "agent/claude/claude-sonnet-5-5")
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["source"], "config");
    assert_eq!(rows[0]["model"], "local-sonnet");
    assert_eq!(rows[0]["group"], "On This Mac");

    // A `:batch` variant someone saved as the default is still surfaced as the selection.
    std::fs::write(
        root.join("settings.json"),
        json!({"default_alias": "anthropic/claude-sonnet-5.5:batch", "default_source": "discovered"})
            .to_string(),
    )
    .unwrap();
    let m = call(&s, "GET", "/v1/models", None).await.unwrap();
    assert_eq!(m["default"], "anthropic/claude-sonnet-5.5:batch", "{m}");
    let row = m["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "anthropic/claude-sonnet-5.5:batch")
        .cloned();
    assert!(row.is_some(), "saved batch default missing: {m}");
    assert!(
        m["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["alias"] == "anthropic/claude-sonnet-5.5:batch"
                || !a["alias"].as_str().unwrap_or("").ends_with(":batch")),
        "{m}"
    );

    d.stop().await;
}
