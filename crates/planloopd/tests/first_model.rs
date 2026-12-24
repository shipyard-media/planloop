//! What answers the first message on a new Mac (kip#184). The config.yaml Kip writes names a
//! local model that most Macs don't run, so the first plan or key that's ready takes over, and a
//! choice someone made never changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxPath, State};
use axum::routing::get;
use axum::{Json, Router};
use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The models part of what Kip and `planloop init` write.
const STARTER: &str = r#"schema: 1
models:
  default: local/coder
  aliases:
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    local/fast:  { base_url: "http://127.0.0.1:9/v1",  model: "mlx-community/Qwen2.5-7B-Instruct-4bit" }
conversations:
  auto_title: false
"#;

/// exeat with the plans and key services signed in so far.
#[derive(Clone, Default)]
struct Exeat {
    plans: Arc<Mutex<Vec<&'static str>>>,
    keys: Arc<Mutex<Vec<&'static str>>>,
}

async fn health(State(st): State<Exeat>) -> Json<Value> {
    let keys = st.keys.lock().unwrap().clone();
    Json(json!({
        "ok": true, "name": "exeat", "session": "ses_1",
        "capabilities": ["approvals", "egress.v1", "subscription.v1"],
        "egress": {"providers": keys}
    }))
}

async fn agents(State(st): State<Exeat>) -> Json<Value> {
    let rows: Vec<Value> = st
        .plans
        .lock()
        .unwrap()
        .iter()
        .map(|p| {
            json!({"name": p, "available": true, "installed": true, "auth": "subscription",
                   "signed_in": true, "subscription_signed_in": true})
        })
        .collect();
    Json(json!({ "agents": rows }))
}

async fn models(AxPath(_): AxPath<String>) -> Json<Value> {
    Json(json!({"data": [
        {"id": "anthropic/claude-opus-5"},
        {"id": "anthropic/claude-sonnet-5"},
    ]}))
}

struct Mac {
    exeat: Exeat,
    root: PathBuf,
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
    _dir: tempfile::TempDir,
}

impl Mac {
    async fn new(config: &str) -> Mac {
        Mac::with_keys(config, &[]).await
    }

    async fn with_keys(config: &str, keys: &[&'static str]) -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let exeat = Exeat::default();
        exeat.keys.lock().unwrap().extend(keys);
        let sock = root.join("exeat.sock");
        let app = Router::new()
            .route("/v1/health", get(health))
            .route("/v1/setup", get(agents))
            .route("/v1/addons", get(agents))
            .route("/v1/egress/{provider}/v1/models", get(models))
            .with_state(exeat.clone());
        let l = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        std::env::set_var("EXEAT_SOCKET", &sock);
        std::fs::write(root.join("config.yaml"), config).unwrap();
        let (socket, stop, handle) = start(&root).await;
        Mac {
            exeat,
            root,
            socket,
            stop,
            handle,
            _dir: dir,
        }
    }

    async fn call(&self, method: &'static str, path: &str, body: Option<Value>) -> Value {
        let (c, path) = (Client::new(self.socket.clone()), path.to_string());
        tokio::task::spawn_blocking(move || c.call(method, &path, body.as_ref()).unwrap())
            .await
            .unwrap()
    }

    /// `GET /v1/models`, once the plans and keys just signed in have reached it.
    async fn default_after(&self, wanted: &str) -> String {
        let mut last = String::new();
        for _ in 0..100 {
            let v = self.call("GET", "/v1/models", None).await;
            last = v["default"].as_str().unwrap().to_string();
            if last.starts_with(wanted) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        last
    }

    fn settings(&self) -> Value {
        std::fs::read(self.root.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    }

    async fn done(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(10), self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn start(
    root: &Path,
) -> (
    PathBuf,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let paths = Paths::under(root);
    let socket = paths.socket.clone();
    let (stop, stopped) = oneshot::channel::<()>();
    let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
        let _ = stopped.await;
    }));
    for _ in 0..2400 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    (socket, stop, handle)
}

fn row<'a>(list: &'a Value, alias: &str) -> &'a Value {
    list["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == alias)
        .unwrap()
}

/// Whether something else on this machine answers where Ollama would; then a Mac with none
/// can't be tried here.
fn ollama_is_here() -> bool {
    std::net::TcpStream::connect("127.0.0.1:11434").is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signing_in_to_a_plan_is_enough_for_the_first_message() {
    let _one = ONE_AT_A_TIME.lock().await;
    if ollama_is_here() {
        return;
    }
    let mac = Mac::new(STARTER).await;

    // Nothing set up: every model is unavailable, so an app can say what Kip needs.
    let list = mac.call("GET", "/v1/models", None).await;
    assert_eq!(list["default"], "local/coder");
    assert_eq!(row(&list, "local/coder")["available"], false);
    assert!(row(&list, "local/coder")["why"]
        .as_str()
        .unwrap()
        .contains("on your Mac"));
    assert!(mac.settings()["default_alias"].is_null());

    // Signed in: the plan's own model is the default, with nothing picked.
    mac.exeat.plans.lock().unwrap().extend(["codex", "claude"]);
    let default = mac.default_after("agent/claude").await;
    assert!(default.starts_with("agent/claude"), "{default}");
    assert_eq!(mac.settings()["default_alias"], json!(default));
    assert_eq!(mac.settings()["default_source"], "subscription");
    let list = mac.call("GET", "/v1/models", None).await;
    assert_eq!(row(&list, &default)["available"], true);

    // It's a choice like any other from then on: a key added later changes nothing.
    mac.exeat.keys.lock().unwrap().push("openrouter");
    mac.exeat.plans.lock().unwrap().clear();
    for _ in 0..3 {
        let v = mac.call("GET", "/v1/models", None).await;
        assert_eq!(v["default"], json!(default));
    }
    mac.done().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_alone_is_enough_too() {
    let _one = ONE_AT_A_TIME.lock().await;
    if ollama_is_here() {
        return;
    }
    let mac = Mac::with_keys(STARTER, &["openrouter"]).await;
    let default = mac.default_after("openrouter/").await;
    assert_eq!(default, "openrouter/anthropic/claude-sonnet-5");
    assert_eq!(mac.settings()["default_source"], "discovered");
    mac.done().await;
}

/// The first message can come before any app asked for the models.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_message_settles_it_as_well() {
    let _one = ONE_AT_A_TIME.lock().await;
    if ollama_is_here() {
        return;
    }
    let mac = Mac::new(STARTER).await;
    mac.exeat.plans.lock().unwrap().push("claude");
    let conv = mac.call("POST", "/v1/conversations", Some(json!({}))).await;
    let path = format!(
        "/v1/conversations/{}/messages",
        conv["id"].as_str().unwrap()
    );
    mac.call("POST", &path, Some(json!({"content": "hello"})))
        .await;
    for _ in 0..200 {
        if !mac.settings()["default_alias"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(mac.settings()["default_alias"]
        .as_str()
        .is_some_and(|a| a.starts_with("agent/claude")));
    mac.done().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_choice_someone_made_stays() {
    let _one = ONE_AT_A_TIME.lock().await;
    if ollama_is_here() {
        return;
    }
    // Picked in an app, though nothing runs it now.
    let mac = Mac::new(STARTER).await;
    let body = json!({"alias": "local/fast"});
    mac.call("PUT", "/v1/models/default", Some(body)).await;
    mac.exeat.plans.lock().unwrap().push("claude");
    let default = mac.default_after("agent/").await;
    assert_eq!(default, "local/fast");
    mac.done().await;

    // Written in config.yaml.
    let mac = Mac::new(&STARTER.replace("qwen2.5-coder:7b", "gemma3:12b")).await;
    mac.exeat.plans.lock().unwrap().push("claude");
    let default = mac.default_after("agent/").await;
    assert_eq!(default, "local/coder");
    assert!(mac.settings()["default_alias"].is_null());
    mac.done().await;
}

/// Someone who runs the local model may do it to keep their words at home. Once it has answered,
/// stopping it doesn't send them to a plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_model_that_ran_once_is_never_replaced() {
    let _one = ONE_AT_A_TIME.lock().await;
    let Ok(l) = tokio::net::TcpListener::bind("127.0.0.1:11434").await else {
        return;
    };
    let app = Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"data": [{"id": "qwen2.5-coder:7b"}]})) }),
    );
    let ollama = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let mac = Mac::new(STARTER).await;
    mac.exeat.plans.lock().unwrap().push("claude");
    let list = mac.call("GET", "/v1/models", None).await;
    assert_eq!(list["default"], "local/coder");
    assert_eq!(row(&list, "local/coder")["available"], true);
    assert_eq!(row(&list, "local/fast")["available"], false);

    ollama.abort();
    let _ = ollama.await;
    let default = mac.default_after("agent/").await;
    assert_eq!(default, "local/coder");
    mac.done().await;
}
