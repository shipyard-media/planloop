//! New models show up by themselves (#173): search reaches everything a service offers, the
//! list without a search stays short, and each plan offers what its own tool says (exeat#82).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// The tests share the process's `EXEAT_SOCKET`.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const FAMILIES: &[&str] = &["anthropic/*", "openai/*", "google/*", "x-ai/*", "claude-*"];

type Lists = Vec<(&'static str, Option<Value>)>;

#[derive(Clone, Default)]
struct Exeat {
    lists: Arc<Mutex<Lists>>,
    /// What planloopd asked to allow.
    allowed: Arc<Mutex<Vec<Value>>>,
    agents: Arc<Mutex<Value>>,
}

impl Exeat {
    /// `None`: the service never answers.
    fn list(&self, provider: &'static str, list: Option<Value>) {
        let mut lists = self.lists.lock().unwrap();
        lists.retain(|(p, _)| *p != provider);
        lists.push((provider, list));
    }

    async fn start(&self, sock: &Path) {
        let app = Router::new()
            .route("/v1/health", get(health))
            .route("/v1/access", get(access))
            .route("/v1/access/clients/planloopd", post(allow))
            .route("/v1/addons", get(agents))
            .route("/v1/setup", get(agents))
            .route("/v1/egress/{provider}/v1/models", get(models))
            .with_state(self.clone());
        let l = tokio::net::UnixListener::bind(sock).unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        // SAFETY: the tests in this binary take ENV_LOCK.
        unsafe {
            std::env::set_var("EXEAT_SOCKET", sock);
        }
    }
}

async fn health(State(st): State<Exeat>) -> Json<Value> {
    let lists = st.lists.lock().unwrap();
    let providers: Vec<&str> = lists.iter().map(|(p, _)| *p).collect();
    Json(json!({"ok": true, "name": "exeat", "session": "ses_1",
        "capabilities": ["egress.v1"], "egress": {"providers": providers}}))
}

async fn access() -> Json<Value> {
    Json(json!({"clients": {"planloopd": {"models": FAMILIES}}}))
}

async fn allow(State(st): State<Exeat>, Json(body): Json<Value>) -> Json<Value> {
    st.allowed.lock().unwrap().push(body);
    Json(json!({"refused": []}))
}

async fn agents(State(st): State<Exeat>) -> Json<Value> {
    Json(json!({"agents": st.agents.lock().unwrap().clone()}))
}

async fn models(State(st): State<Exeat>, AxPath(provider): AxPath<String>) -> Response {
    let found = {
        let lists = st.lists.lock().unwrap();
        lists.iter().find(|(p, _)| *p == provider).cloned()
    };
    match found {
        Some((_, Some(list))) => Json(list).into_response(),
        Some((_, None)) => {
            tokio::time::sleep(Duration::from_secs(60)).await;
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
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

const CONFIG: &str = "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: q }\n";

async fn call(d: &Daemon, method: &'static str, path: &'static str, body: Option<Value>) -> Value {
    let c = d.client();
    tokio::task::spawn_blocking(move || c.call(method, path, body.as_ref()).unwrap())
        .await
        .unwrap()
}

fn aliases<'a>(v: &'a Value, list: &str) -> Vec<&'a str> {
    let rows = v[list].as_array().unwrap();
    rows.iter().filter_map(|r| r["alias"].as_str()).collect()
}

/// A long catalog whose newest models come last and carry the dates that say so.
fn long_catalog() -> Value {
    let mut data: Vec<Value> = (0..400)
        .map(|i| json!({"id": format!("maker{}/filler-{i}b", i % 50), "created": i}))
        .collect();
    for (id, created) in [
        ("anthropic/claude-opus-5.5", 1000),
        ("anthropic/claude-haiku-5.5", 1001),
        ("anthropic/claude-sonnet-5.6", 2000),
        ("anthropic/claude-opus-5.6", 2001),
        ("anthropic/claude-opus-5.6:batch", 2001),
        ("openai/gpt-6.3-astra", 1500),
        ("zorblax/quux-9", 2002),
    ] {
        data.push(json!({"id": id, "created": created, "supported_parameters": ["tools"]}));
    }
    data.push(json!({"id": "google/paint-4", "created": 3000,
        "architecture": {"output_modalities": ["image"]}}));
    json!({ "data": data })
}

#[tokio::test]
async fn search_reaches_every_model_and_a_found_one_can_be_picked() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let ex = Exeat::default();
    ex.list("openrouter", Some(long_catalog()));
    ex.start(&dir.path().join("exeat.sock")).await;
    std::fs::write(dir.path().join("config.yaml"), CONFIG).unwrap();
    let d = Daemon::start(dir.path()).await;

    let m = call(&d, "GET", "/v1/models", None).await;
    let (shown, more) = (aliases(&m, "aliases"), aliases(&m, "more"));
    assert!(shown.len() <= 21, "{shown:?}");
    for id in ["claude-opus-5.6", "claude-sonnet-5.6", "claude-haiku-5.5"] {
        let alias = format!("openrouter/anthropic/{id}");
        assert!(shown.contains(&alias.as_str()), "{alias} not in {shown:?}");
    }
    // The rest is there to be found, each once: older ones and families nobody knows.
    let quux = "openrouter/zorblax/quux-9";
    assert!(more.contains(&"openrouter/anthropic/claude-opus-5.5"));
    assert!(shown.contains(&quux) || more.contains(&quux));
    assert!(more.iter().all(|a| !shown.contains(a)));
    let found = shown
        .iter()
        .chain(&more)
        .filter(|a| a.starts_with("openrouter/"));
    assert_eq!(
        found.count(),
        406,
        "{:?}",
        shown
            .iter()
            .filter(|a| !a.starts_with("openrouter/"))
            .collect::<Vec<_>>()
    );
    for hidden in [
        "openrouter/anthropic/claude-opus-5.6:batch",
        "openrouter/google/paint-4",
    ] {
        assert!(!shown.contains(&hidden) && !more.contains(&hidden));
    }
    let row = |id: &str| {
        let rows = m["more"].as_array().unwrap().iter();
        rows.chain(m["aliases"].as_array().unwrap())
            .find(|r| r["alias"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(row("openrouter/anthropic/claude-opus-5.6")["legacy"], false);
    let old = row("openrouter/anthropic/claude-opus-5.5");
    assert_eq!(old["legacy"], true);
    assert_eq!(old["name"], "Claude Opus 5.5");
    assert_eq!(old["provider_name"], "OpenRouter");
    // Nothing became the default by being new.
    assert_eq!(m["default"], "local/coder");

    // One of a family the sandbox settings allow needs nothing more.
    let pick = json!({"alias": "openrouter/anthropic/claude-opus-5.6"});
    let set = call(&d, "PUT", "/v1/models/default", Some(pick.clone())).await;
    assert_eq!(set["default"], pick["alias"]);
    assert!(ex.allowed.lock().unwrap().is_empty());
    // One of a maker they don't name is allowed by being picked, and only that one.
    call(
        &d,
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": quux})),
    )
    .await;
    assert_eq!(
        *ex.allowed.lock().unwrap(),
        [json!({"providers": ["openrouter"], "models": ["zorblax/quux-9"]})]
    );
    // Never one the service doesn't list, nor a pattern.
    for alias in ["openrouter/zorblax/*", "openrouter/nobody/nothing-1"] {
        call(
            &d,
            "PUT",
            "/v1/models/default",
            Some(json!({"alias": alias})),
        )
        .await;
    }
    assert_eq!(ex.allowed.lock().unwrap().len(), 1);

    // The one picked is listed without a search from then on.
    call(
        &d,
        "PUT",
        "/v1/models/default",
        Some(json!({"alias": quux})),
    )
    .await;
    let m = call(&d, "GET", "/v1/models", None).await;
    assert_eq!(
        aliases(&m, "aliases")
            .iter()
            .filter(|a| **a == quux)
            .count(),
        1
    );
    assert!(!aliases(&m, "more").contains(&quux));
    d.stop().await;
}

#[tokio::test]
async fn a_service_that_does_not_answer_keeps_the_models_it_had() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let ex = Exeat::default();
    ex.list("openrouter", Some(long_catalog()));
    ex.list("anthropic", None);
    ex.start(&dir.path().join("exeat.sock")).await;
    std::fs::write(dir.path().join("config.yaml"), CONFIG).unwrap();
    let d = Daemon::start(dir.path()).await;

    // One that never sent a list doesn't hold up the others.
    let started = std::time::Instant::now();
    let m = call(&d, "GET", "/v1/models", None).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    let shown = aliases(&m, "aliases");
    assert!(shown.contains(&"anthropic/claude-opus-5-6"), "{shown:?}");
    assert!(shown.contains(&"openrouter/anthropic/claude-opus-5.6"));
    assert!(m["egress"]["models"]["anthropic"]["error"].is_string());

    // And one that did keeps it, also after the caches are dropped.
    ex.list("openrouter", Some(json!("not a list")));
    ex.lists.lock().unwrap().retain(|(p, _)| *p != "anthropic");
    let alias = json!({"alias": "local/coder"});
    call(&d, "PUT", "/v1/models/default", Some(alias)).await;
    ex.list("openrouter", None);
    let m = call(&d, "GET", "/v1/models", None).await;
    assert!(aliases(&m, "more").contains(&"openrouter/anthropic/claude-opus-5.5"));
    d.stop().await;
}

#[tokio::test]
async fn a_plan_offers_what_its_tool_says() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let ex = Exeat::default();
    *ex.agents.lock().unwrap() = json!([
        {"name": "claude", "available": true, "active": true, "installed": true,
         "subscription_signed_in": true, "auth": "subscription",
         "models": [
            {"id": "claude-opus-5-6", "default": true},
            {"id": "claude-lyric-1", "name": "Claude Lyric"},
            {"id": "claude-haiku-5-5"}]},
    ]);
    ex.start(&dir.path().join("exeat.sock")).await;
    std::fs::write(dir.path().join("config.yaml"), CONFIG).unwrap();
    std::fs::write(
        Paths::under(dir.path()).home.join("settings.json"),
        json!({"default_alias": "agent/claude/claude-opus-5-5", "default_source": "subscription"})
            .to_string(),
    )
    .unwrap();
    let d = Daemon::start(dir.path()).await;
    let m = call(&d, "GET", "/v1/models", None).await;
    let row = |id: &str| {
        let alias = format!("agent/claude/{id}");
        let rows = m["aliases"].as_array().unwrap();
        rows.iter()
            .find(|r| r["alias"] == *alias)
            .unwrap_or_else(|| panic!("no {alias} in {rows:?}"))
            .clone()
    };
    assert_eq!(row("claude-opus-5-6")["name"], "Claude Opus 5.6");
    assert_eq!(row("claude-opus-5-6")["agent_default"], true);
    assert_eq!(row("claude-lyric-1")["name"], "Claude Lyric");
    // What the person had picked stays the default, and stays listed.
    assert_eq!(m["default"], "agent/claude/claude-opus-5-5");
    assert_eq!(row("claude-opus-5-5")["default"], true);
    assert_eq!(row("claude-opus-5-5")["legacy"], true);
    d.stop().await;
}
