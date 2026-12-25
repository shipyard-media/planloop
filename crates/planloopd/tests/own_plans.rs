//! Each person signs in to their own plan (kip#137), and Kip answers them on it. A Kip with one
//! person in it works as it always did.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use futures_util::stream;
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

const OWNER: &str = "";

/// exeat, keeping each person's Claude sign-in apart. The owner's is there from the start.
#[derive(Clone)]
struct Exeat {
    signed_in: Arc<Mutex<BTreeSet<String>>>,
    waiting: Arc<Mutex<BTreeSet<String>>>,
    /// Sign-in and people requests: who asked, and method and path.
    seen: Arc<Mutex<Vec<(String, String)>>>,
    /// Sandboxes started: for whom, and the body.
    sessions: Arc<Mutex<Vec<(String, Value)>>>,
    asked: Arc<Mutex<Vec<String>>>,
    keeps_sign_ins: Arc<Mutex<bool>>,
    /// Why a sandbox doesn't start.
    refusal: Arc<Mutex<&'static str>>,
    no_key: Arc<Mutex<bool>>,
}

/// Who has ChatGPT signed in too.
fn chatgpt(me: &str) -> String {
    format!("{me}+codex")
}

fn who(h: &HeaderMap) -> String {
    h.get("x-exeat-person")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default()
}

fn named(mut v: Value, me: &str) -> Response {
    if !me.is_empty() {
        v["person"] = json!(me);
    }
    axum::Json(v).into_response()
}

async fn health(State(st): State<Exeat>) -> Response {
    let keys: &[&str] = if *st.no_key.lock().unwrap() {
        &[]
    } else {
        &["openrouter"]
    };
    axum::Json(json!({
        "ok": true, "name": "exeat", "session": "ses_1",
        "capabilities": ["egress.v1", "mcp_bridge", "person_sign_in"],
        "egress": {"providers": keys}
    }))
    .into_response()
}

async fn setup(State(st): State<Exeat>, h: HeaderMap) -> Response {
    let me = who(&h);
    let codex = st.signed_in.lock().unwrap().contains(&chatgpt(&me));
    let claude = st.signed_in.lock().unwrap().contains(&me);
    let v = json!({"agents": [
        {"name": "claude", "available": true, "auth": "api-key", "subscription_signed_in": claude},
        {"name": "codex", "available": true, "auth": "api-key", "subscription_signed_in": codex},
    ]});
    named(v, &me)
}

async fn addons(State(st): State<Exeat>, h: HeaderMap) -> Response {
    let me = who(&h);
    let codex = st.signed_in.lock().unwrap().contains(&chatgpt(&me));
    let claude = st.signed_in.lock().unwrap().contains(&me);
    let v = json!({"agents": [
        {"name": "claude", "installed": true, "can_sign_in": true, "subscription_signed_in": claude},
        {"name": "codex", "installed": codex, "can_sign_in": true, "subscription_signed_in": codex},
    ]});
    named(v, &me)
}

async fn add_tool(State(st): State<Exeat>, h: HeaderMap, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    st.seen
        .lock()
        .unwrap()
        .push((who(&h), format!("POST /v1/addons {}", body["name"])));
    (
        StatusCode::ACCEPTED,
        axum::Json(json!({"agent": body["name"], "building": true})),
    )
        .into_response()
}

async fn sign_in(
    State(st): State<Exeat>,
    method: Method,
    uri: Uri,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    let me = who(&h);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.seen
        .lock()
        .unwrap()
        .push((me.clone(), format!("{method} {}", uri.path())));
    let mut signed = st.signed_in.lock().unwrap();
    let mut waiting = st.waiting.lock().unwrap();
    let mut account = Value::Null;
    match method {
        Method::POST if body["code"] == "right" => {
            waiting.remove(&me);
            signed.insert(me.clone());
            account = json!({"status": "signed_in", "url": null, "user_code": null, "needs_code": false, "error": null});
        }
        Method::POST => {
            waiting.insert(me.clone());
        }
        Method::DELETE => {
            waiting.remove(&me);
            if uri.query() != Some("cancel_only=true") {
                signed.remove(&me);
            }
        }
        _ => {}
    }
    if waiting.contains(&me) {
        account = json!({"status": "needs_code", "url": "https://claude.ai/oauth?x=1", "user_code": null, "needs_code": true, "error": null, "expires_in": 840});
    }
    let v = json!({
        "agent": "claude",
        "methods": [{"id": "claude-subscription", "kind": "subscription", "signed_in": signed.contains(&me)}],
        "account": account,
        "subscription_signed_in": signed.contains(&me),
    });
    named(v, &me)
}

async fn person(
    State(st): State<Exeat>,
    method: Method,
    h: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    st.seen
        .lock()
        .unwrap()
        .push((who(&h), format!("{method} /v1/people/{id}")));
    if *st.keeps_sign_ins.lock().unwrap() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    st.signed_in.lock().unwrap().remove(&id);
    axum::Json(json!({"person": id, "removed": true})).into_response()
}

async fn session(State(st): State<Exeat>, h: HeaderMap, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let error = match body["agent"].as_str() {
        Some("codex") => "no containers in this test",
        _ => *st.refusal.lock().unwrap(),
    };
    st.sessions.lock().unwrap().push((who(&h), body));
    (StatusCode::CONFLICT, axum::Json(json!({"error": error}))).into_response()
}

async fn events() -> Response {
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::pending::<
            Result<Bytes, Infallible>,
        >()))
        .unwrap()
}

async fn models(AxPath(_): AxPath<String>) -> Response {
    axum::Json(json!({"data": [{"id": "anthropic/claude-sonnet-5"}, {"id": "openai/gpt-5.2"}]}))
        .into_response()
}

async fn completions(State(st): State<Exeat>, h: HeaderMap, body: Bytes) -> Response {
    let _ = body;
    st.asked.lock().unwrap().push(who(&h));
    let chunks: Vec<Result<Bytes, Infallible>> = [
        json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hello there."},"finish_reason":null}]}).to_string(),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}).to_string(),
        "[DONE]".to_string(),
    ]
    .into_iter()
    .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
    .collect();
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

struct Kip {
    base: String,
}

impl Kip {
    async fn call(&self, token: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
        let r = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, token: &str, path: &str) -> Value {
        self.call(token, Method::GET, path, Value::Null).await.1
    }

    /// Adds someone and pairs their iPhone: `(id, token)`.
    async fn add(&self, mac: &str, name: &str) -> (String, String) {
        let (s, added) = self
            .call(mac, Method::POST, "/v1/people", json!({"name": name}))
            .await;
        assert_eq!(s, 201, "{added}");
        let code = added["person"]["pairing"]["code"].clone();
        let (_, paired) = self
            .call(
                "",
                Method::POST,
                "/v1/pair",
                json!({"code": code, "name": "iPhone"}),
            )
            .await;
        (
            added["person"]["id"].as_str().unwrap().to_string(),
            paired["token"].as_str().unwrap().to_string(),
        )
    }

    /// Everything the device hears from now on.
    async fn listen(&self, token: &str) -> Arc<Mutex<Vec<String>>> {
        let mut r = reqwest::Client::new()
            .get(format!("{}/v1/events", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let list = heard.clone();
        tokio::spawn(async move {
            while let Ok(Some(b)) = r.chunk().await {
                list.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&b).to_string());
            }
        });
        heard
    }

    async fn say(&self, token: &str, body: Value) -> (u16, Value) {
        let (_, conv) = self
            .call(token, Method::POST, "/v1/conversations", json!({}))
            .await;
        let conv = conv["id"].as_str().unwrap().to_string();
        let path = format!("/v1/conversations/{conv}/messages");
        self.call(token, Method::POST, &path, body).await
    }

    /// Where each plan stands for whoever's device this is.
    async fn plans(&self, token: &str) -> BTreeMap<String, String> {
        let v = self.get(token, "/v1/plans").await;
        v["plans"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|p| {
                let s = |k: &str| p[k].as_str().unwrap().to_string();
                (s("id"), s("state"))
            })
            .collect()
    }
}

/// Waits until `heard` has an event with `word` in it.
async fn hears(heard: &Arc<Mutex<Vec<String>>>, word: &str) -> String {
    for _ in 0..400 {
        if let Some(e) = heard.lock().unwrap().iter().find(|e| e.contains(word)) {
            return e.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {word} in {:?}", heard.lock().unwrap());
}

/// Waits until `list` holds more than `n` things.
async fn more_than<T>(list: &Arc<Mutex<Vec<T>>>, n: usize) {
    for _ in 0..400 {
        if list.lock().unwrap().len() > n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("nothing more came");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everyone_answers_on_their_own_plan_and_one_person_notices_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let st = Exeat {
        signed_in: Arc::new(Mutex::new([OWNER.to_string()].into())),
        waiting: Arc::default(),
        seen: Arc::default(),
        sessions: Arc::default(),
        asked: Arc::default(),
        keeps_sign_ins: Arc::default(),
        no_key: Arc::default(),
        refusal: Arc::new(Mutex::new("no containers in this test")),
    };
    let sock = root.join("exeat.sock");
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/setup", get(setup))
        .route("/v1/addons", get(addons).post(add_tool))
        .route("/v1/events", get(events))
        .route("/v1/sign-in/{*rest}", any(sign_in))
        .route("/v1/people/{id}", any(person))
        .route("/v1/sessions", post(session))
        .route("/v1/egress/{provider}/v1/models", get(models))
        .route(
            "/v1/egress/{provider}/v1/chat/completions",
            post(completions),
        )
        .with_state(st.clone());
    let exeat = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move { axum::serve(exeat, app).await.unwrap() });
    std::env::set_var("EXEAT_SOCKET", &sock);
    std::env::set_var(planloopd::spaces::BIN_ENV, env!("CARGO_BIN_EXE_planloopd"));
    std::fs::write(
        root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: \"mock\" }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let paths = Paths::under(root);
    let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
    let devices = Devices::new(&paths);
    let mac = devices.add("This Mac", true).unwrap().token;
    let listener = tokio::net::TcpListener::bind(remote.addr).await.unwrap();
    let kip = Kip {
        base: Remote::base_url(listener.local_addr().unwrap()),
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let handle = tokio::spawn(serve_with(
        ServeOptions {
            paths: paths.clone(),
            home: None,
        },
        Some(RemoteListener {
            listener,
            public_url: None,
            tailscale: Tailscale {
                cli: Some(root.join("no-tailscale-here")),
            },
        }),
        async move {
            let _ = stopped.await;
        },
    ));
    for _ in 0..2400 {
        if std::os::unix::net::UnixStream::connect(&paths.socket).is_ok() || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // ONE PERSON, as today: the plan signed in before this version is there, a chat runs on it,
    // and nothing asks who they are or wants a sign-in.
    let list = kip.get(&mac, "/v1/models").await;
    assert!(list.to_string().contains("agent/claude"), "{list}");
    let alias = json!({"alias": "agent/claude"});
    let (s, v) = kip
        .call(&mac, Method::PUT, "/v1/models/default", alias)
        .await;
    assert_eq!((s, &v["default"]), (200, &json!("agent/claude")));
    let (s, v) = kip.say(&mac, json!({"content": "Hi"})).await;
    assert_eq!(s, 202, "{v}");
    more_than(&st.sessions, 0).await;
    let (person, body) = st.sessions.lock().unwrap()[0].clone();
    assert_eq!(person, OWNER);
    assert_eq!(body["agent"], "claude");
    assert_eq!(body["auth"], "subscription");
    assert!(body.get("person").is_none(), "{body}");
    let people = kip.get(&mac, "/v1/people").await;
    assert_eq!(people["people"].as_array().unwrap().len(), 1, "{people}");
    let me = kip.get(&mac, "/v1/me").await;
    assert_eq!(me["person"]["owner"], json!(true));
    assert_eq!(kip.plans(&mac).await["claude"], "ready");
    assert!(
        st.seen.lock().unwrap().is_empty(),
        "{:?}",
        st.seen.lock().unwrap()
    );
    assert!(!root.join("people").exists());

    // Someone joins. With no plan of their own they use the family's key, as before.
    let (sam_id, sam) = kip.add(&mac, "Sam").await;
    let (ana_id, ana) = kip.add(&mac, "Ana").await;
    let key_model = json!("openrouter/anthropic/claude-sonnet-5");
    let list = kip.get(&sam, "/v1/models").await;
    assert_eq!(list["default"], key_model);
    assert!(!list.to_string().contains("agent/"), "{list}");
    let (s, _) = kip.say(&sam, json!({"content": "Hi"})).await;
    assert_eq!(s, 202);
    more_than(&st.asked, 0).await;
    assert_eq!(st.asked.lock().unwrap()[0], sam_id);
    let plans = kip.get(&sam, "/v1/plans").await;
    assert_eq!(plans["person"], json!(sam_id));
    let plans = kip.plans(&sam).await;
    assert_eq!(plans["claude"], "sign_in");
    assert_eq!(plans["codex"], "not_added");
    let hi = json!({"content": "Hi", "alias": "agent/claude"});
    let (s, v) = kip.say(&sam, hi.clone()).await;
    assert_eq!(s, 409);
    assert!(v["error"].as_str().unwrap().contains("own account"), "{v}");

    // A job a plan suits: Sam is offered one of their own under the answer, until they answer.
    // The owner never is.
    let code = json!({"content": "Read every source file here:\n```js\nlet a = 1\n```\nand explain the code.", "client": "kip"});
    let sam_hears = kip.listen(&sam).await;
    let mac_hears = kip.listen(&mac).await;
    kip.say(&sam, code.clone()).await;
    hears(&sam_hears, "plans.offer").await;
    let answered = "/v1/plans/offer/dismiss";
    let (s, _) = kip.call(&sam, Method::POST, answered, json!({})).await;
    assert_eq!(s, 200);
    hears(&sam_hears, "plans.offer_answered").await;
    let n = st.asked.lock().unwrap().len();
    let heard = kip.listen(&sam).await;
    kip.say(&sam, code.clone()).await;
    more_than(&st.asked, n).await;
    hears(&heard, "\"success\"").await;
    assert!(!format!("{:?}", heard.lock().unwrap()).contains("plans.offer"));

    // What a plan needs can be added from the iPhone, but Grok only on the Mac.
    let (s, _) = kip
        .call(&sam, Method::POST, "/v1/plans/codex/tool", json!({}))
        .await;
    assert_eq!(s, 202);
    let added = (sam_id.clone(), "POST /v1/addons \"codex\"".to_string());
    assert_eq!(std::mem::take(&mut *st.seen.lock().unwrap()), [added]);
    let (s, _) = kip
        .call(&sam, Method::POST, "/v1/plans/grok/tool", json!({}))
        .await;
    assert_eq!(s, 409);

    // Sam signs in from the iPhone. A key never goes that way.
    let path = "/v1/plans/claude/sign-in";
    let key = json!({"value": "sk-ant-x"});
    assert_eq!(kip.call(&sam, Method::POST, path, key).await.0, 400);
    let old = "/v1/coding-agents/claude/sign-in";
    let body = json!({"method": "claude-subscription"});
    assert_eq!(kip.call(&sam, Method::POST, old, body).await.0, 403);
    assert!(st.seen.lock().unwrap().is_empty());
    let (s, v) = kip.call(&sam, Method::POST, path, json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["signed_in"], json!(false));
    assert_eq!(v["sign_in"]["state"], "waiting");
    assert_eq!(v["sign_in"]["url"], "https://claude.ai/oauth?x=1");
    assert_eq!(v["sign_in"]["paste_code"], json!(true));
    assert_eq!(v["sign_in"]["expires_in"], json!(840));
    // Nobody else sees it.
    assert_eq!(kip.get(&ana, path).await["sign_in"], Value::Null);
    let (_, v) = kip
        .call(&sam, Method::POST, path, json!({"code": "right"}))
        .await;
    assert_eq!(v["signed_in"], json!(true), "{v}");
    assert_eq!(v["sign_in"]["state"], "done");

    // Quick questions stay as they are, and a job that suits the plan goes to it.
    let list = kip.get(&sam, "/v1/models").await;
    assert_eq!(list["default"], key_model, "{list}");
    let sandboxes = st.sessions.lock().unwrap().len();
    kip.say(&sam, json!({"content": "Hi again", "client": "kip"}))
        .await;
    more_than(&st.asked, 2).await;
    assert_eq!(st.sessions.lock().unwrap().len(), sandboxes);
    let sam_hears = kip.listen(&sam).await;
    kip.say(&sam, code.clone()).await;
    more_than(&st.sessions, sandboxes).await;
    let (person, body) = st.sessions.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (person, &body["auth"]),
        (sam_id.clone(), &json!("subscription"))
    );
    hears(&sam_hears, "\"success\"").await;

    // The plan is at its limit: the family's key answers, and Kip says so once with the time.
    let ready = jiff::Timestamp::now().as_second() / 60 * 60 + 7200;
    let limit: &'static str = format!("Claude usage limit reached|{ready}").leak();
    *st.refusal.lock().unwrap() = limit;
    let agents = |st: &Exeat| -> Vec<String> {
        let all = st.sessions.lock().unwrap();
        all.iter()
            .map(|(_, b)| b["agent"].as_str().unwrap().to_string())
            .collect()
    };
    let (keyed, started) = (st.asked.lock().unwrap().len(), agents(&st).len());
    let sam_hears = kip.listen(&sam).await;
    kip.say(&sam, code.clone()).await;
    let said = hears(&sam_hears, "plans.at_limit").await;
    for part in [
        "\"plan\":\"claude\"",
        "\"answers_with\":\"key\"",
        "\"provider_name\":\"OpenRouter\"",
        "\"stopped\":false",
        &jiff::Timestamp::from_second(ready).unwrap().to_string(),
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }
    more_than(&st.asked, keyed).await;
    hears(&sam_hears, "\"success\"").await;
    let sam_hears = kip.listen(&sam).await;
    kip.say(&sam, code.clone()).await;
    hears(&sam_hears, "\"success\"").await;
    assert!(!format!("{:?}", sam_hears.lock().unwrap()).contains("at_limit"));
    assert_eq!(
        agents(&st).len(),
        started + 1,
        "a resting plan is left alone"
    );

    // Sam's other plan goes first.
    st.signed_in.lock().unwrap().insert(chatgpt(&sam_id));
    assert_eq!(kip.plans(&sam).await["codex"], "ready");
    kip.say(&sam, code.clone()).await;
    more_than(&st.sessions, started + 1).await;
    assert_eq!(agents(&st).last().unwrap(), "codex");
    st.signed_in.lock().unwrap().remove(&chatgpt(&sam_id));
    kip.plans(&sam).await;

    // The owner's own chat is on the plan: it carries on with the key as well.
    let keyed = st.asked.lock().unwrap().len();
    let mac_hears_limit = kip.listen(&mac).await;
    let hello = json!({"content": "Hi", "client": "kip"});
    kip.say(&mac, hello.clone()).await;
    let said = hears(&mac_hears_limit, "plans.at_limit").await;
    assert!(said.contains("OpenRouter"), "{said}");
    more_than(&st.asked, keyed).await;
    assert_eq!(st.asked.lock().unwrap().last().unwrap(), OWNER);
    hears(&mac_hears_limit, "\"success\"").await;

    // Ready again: Sam's plan takes the job.
    let file = root.join("people").join(&sam_id).join("settings.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    v["plans_limited"]["claude"]["until"] = json!("2026-01-01T00:00:00Z");
    std::fs::write(&file, v.to_string()).unwrap();

    // The sign-in ended: said once, with the answer. Until Sam signs in again it gets no jobs.
    *st.refusal.lock().unwrap() = "claude: not signed in";
    let keyed = st.asked.lock().unwrap().len();
    let sam_hears = kip.listen(&sam).await;
    kip.say(&sam, code.clone()).await;
    let ended = hears(&sam_hears, "plans.sign_in_ended").await;
    assert!(ended.contains("\"plan\":\"claude\""), "{ended}");
    more_than(&st.asked, keyed).await;
    assert_eq!(kip.plans(&sam).await["claude"], "sign_in_again");
    let (sandboxes, keyed) = (
        st.sessions.lock().unwrap().len(),
        st.asked.lock().unwrap().len(),
    );
    kip.say(&sam, code.clone()).await;
    more_than(&st.asked, keyed).await;
    assert_eq!(st.sessions.lock().unwrap().len(), sandboxes);
    kip.call(&sam, Method::POST, path, json!({})).await;
    kip.call(&sam, Method::POST, path, json!({"code": "right"}))
        .await;
    assert_eq!(kip.plans(&sam).await["claude"], "ready");
    assert!(!format!("{:?}", mac_hears.lock().unwrap()).contains("plans.offer"));

    // It is Sam's alone: Ana still uses the key, and the owner learns only that Sam has one.
    assert_eq!(kip.plans(&ana).await["claude"], "sign_in");
    assert_eq!(kip.get(&ana, "/v1/models").await["default"], key_model);
    assert_eq!(kip.say(&ana, hi).await.0, 409);
    let people = kip.get(&mac, "/v1/people").await;
    let sams = &people["people"][1];
    assert_eq!(sams["model"]["own_plan"], json!(true), "{sams}");
    assert_eq!(sams["model"]["alias"], key_model);
    assert_eq!(sams["devices"], json!(1));
    assert!(!sams.to_string().contains("agent/"), "{sams}");
    assert_eq!(people["people"][2]["model"]["own_plan"], json!(false));
    // Once Sam picks the plan for everything, that is theirs alone to change.
    let mine = json!({"alias": "agent/claude"});
    let set = "/v1/models/default";
    assert_eq!(kip.call(&sam, Method::PUT, set, mine).await.0, 200);
    let people = kip.get(&mac, "/v1/people").await;
    let sams = json!({"alias": null, "can_chat": true, "own_plan": true});
    assert_eq!(people["people"][1]["model"], sams);
    let theirs = format!("/v1/people/{sam_id}/model");
    let pick = json!({"alias": "openrouter/openai/gpt-5.2"});
    assert_eq!(kip.call(&mac, Method::PUT, &theirs, pick).await.0, 409);

    // Signing out takes Sam back to the key, and leaves the owner's plan alone.
    let (s, v) = kip.call(&sam, Method::DELETE, path, Value::Null).await;
    assert_eq!((s, &v["signed_in"]), (200, &json!(false)), "{v}");
    assert_eq!(kip.get(&sam, "/v1/models").await["default"], key_model);
    assert_eq!(kip.plans(&mac).await["claude"], "ready");
    let people = kip.get(&mac, "/v1/people").await;
    assert_eq!(people["people"][1]["model"]["own_plan"], json!(false));

    // Ana signs in, then leaves: exeat is told to forget Ana's sign-ins, and if it can't, Ana
    // stays listed to be removed again.
    kip.call(&ana, Method::POST, path, json!({"code": "right"}))
        .await;
    assert!(st.signed_in.lock().unwrap().contains(&ana_id));
    let gone = format!("/v1/people/{ana_id}");
    *st.keeps_sign_ins.lock().unwrap() = true;
    assert_eq!(
        kip.call(&mac, Method::DELETE, &gone, Value::Null).await.0,
        503
    );
    assert!(kip
        .get(&mac, "/v1/people")
        .await
        .to_string()
        .contains("Ana"));
    *st.keeps_sign_ins.lock().unwrap() = false;
    assert_eq!(
        kip.call(&mac, Method::DELETE, &gone, Value::Null).await.0,
        204
    );
    assert!(!kip
        .get(&mac, "/v1/people")
        .await
        .to_string()
        .contains("Ana"));
    assert!(!st.signed_in.lock().unwrap().contains(&ana_id));
    assert!(st.signed_in.lock().unwrap().contains(OWNER));
    let last = st.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last, (OWNER.to_string(), format!("DELETE {gone}")));

    // With no key nobody else can answer. Kip can do it when the plan is ready again.
    *st.no_key.lock().unwrap() = true;
    *st.refusal.lock().unwrap() = limit;
    let heard = kip.listen(&mac).await;
    let (_, sent) = kip.say(&mac, hello.clone()).await;
    let said = hears(&heard, "plans.at_limit").await;
    assert!(said.contains("\"stopped\":true"), "{said}");
    assert!(said.contains("\"answers_with\":null"), "{said}");
    let event: Value = serde_json::from_str(
        said.lines()
            .find(|l| l.contains("plans.at_limit"))
            .unwrap()
            .trim_start_matches("data: "),
    )
    .unwrap();
    let body = json!({"conv": event["conv"], "run": sent["run"]});
    let (s, v) = kip
        .call(&mac, Method::POST, "/v1/plans/claude/later", body)
        .await;
    assert_eq!(s, 200, "{v}");
    let waiting = kip.get(&mac, "/v1/schedule").await.to_string();
    assert!(waiting.contains("\"text\":\"Hi\""), "{waiting}");
    let conv = event["conv"].as_str().unwrap();
    let again = kip
        .get(&mac, &format!("/v1/conversations/{conv}/messages"))
        .await;
    assert_eq!(again["plan_limits"][0]["stopped"], json!(true), "{again}");

    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("shutdown hung")
        .unwrap()
        .unwrap();
}
