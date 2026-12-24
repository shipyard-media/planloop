//! Which model a family member's Kip answers with (kip#202): one behind a saved key from the
//! first message on, never one from the owner's plan.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// exeat with the owner's Claude plan signed in, and the key services in `keys`.
#[derive(Clone, Default)]
struct Exeat {
    keys: Arc<Mutex<Vec<String>>>,
    /// Each model asked for with a key: `openrouter anthropic/claude-sonnet-5`.
    asked: Arc<Mutex<Vec<String>>>,
    /// Sessions started, which a family member's chat must never do with a plan.
    sessions: Arc<Mutex<Vec<Value>>>,
}

async fn health(State(st): State<Exeat>) -> Response {
    axum::Json(json!({
        "ok": true, "name": "exeat", "session": "ses_1",
        "capabilities": ["approvals", "egress.v1", "subscription.v1"],
        "egress": {"providers": st.keys.lock().unwrap().clone()}
    }))
    .into_response()
}

async fn setup() -> Response {
    axum::Json(json!({"agents": [
        {"name": "claude", "available": true, "auth": "subscription", "subscription_signed_in": true}
    ]}))
    .into_response()
}

async fn addons() -> Response {
    axum::Json(json!({"agents": [
        {"name": "claude", "installed": true, "signed_in": true, "subscription_signed_in": true}
    ]}))
    .into_response()
}

async fn models(AxPath(_): AxPath<String>) -> Response {
    axum::Json(json!({"data": [
        {"id": "anthropic/claude-opus-5"},
        {"id": "anthropic/claude-sonnet-5"},
        {"id": "openai/gpt-5.2"},
    ]}))
    .into_response()
}

async fn completions(
    State(st): State<Exeat>,
    AxPath(provider): AxPath<String>,
    body: Bytes,
) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.asked
        .lock()
        .unwrap()
        .push(format!("{provider} {}", v["model"].as_str().unwrap_or("")));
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

async fn session(State(st): State<Exeat>, body: Bytes) -> Response {
    st.sessions
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
    axum::http::StatusCode::FORBIDDEN.into_response()
}

async fn call(base: &str, token: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

/// Adds someone and pairs their first device: `(id, token)`.
async fn add(base: &str, mac: &str, body: Value) -> (String, String) {
    let (s, added) = call(base, mac, Method::POST, "/v1/people", body).await;
    assert_eq!(s, 201, "{added}");
    let code = added["person"]["pairing"]["code"].clone();
    let (s, paired) = call(
        base,
        "",
        Method::POST,
        "/v1/pair",
        json!({"code": code, "name": "iPhone"}),
    )
    .await;
    assert_eq!(s, 201, "{paired}");
    (
        added["person"]["id"].as_str().unwrap().to_string(),
        paired["token"].as_str().unwrap().to_string(),
    )
}

async fn message(base: &str, token: &str, body: Value) -> (u16, Value, String) {
    let (s, conv) = call(base, token, Method::POST, "/v1/conversations", json!({})).await;
    assert_eq!(s, 201, "{conv}");
    let conv = conv["id"].as_str().unwrap().to_string();
    let (s, v) = call(
        base,
        token,
        Method::POST,
        &format!("/v1/conversations/{conv}/messages"),
        body,
    )
    .await;
    (s, v, conv)
}

async fn answered(base: &str, token: &str, conv: &str) {
    let mut last = Value::Null;
    for _ in 0..400 {
        let path = format!("/v1/conversations/{conv}/messages");
        last = call(base, token, Method::GET, &path, Value::Null).await.1;
        if last.to_string().contains("Hello there.") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer: {last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_family_member_answers_with_a_key_and_never_the_owners_plan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let st = Exeat::default();
    let sock = root.join("exeat.sock");
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/setup", get(setup))
        .route("/v1/addons", get(addons))
        .route("/v1/sessions", post(session))
        .route("/v1/runs", post(session))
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

    // The config Kip writes: a local model that nothing serves.
    std::fs::write(
        root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: \"mock\" }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let paths = Paths::under(root);
    let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
    let mac = Devices::new(&paths).add("This Mac", true).unwrap().token;
    let listener = tokio::net::TcpListener::bind(remote.addr).await.unwrap();
    let base = Remote::base_url(listener.local_addr().unwrap());
    let socket = paths.socket.clone();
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
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The owner chats with their plan. No key is saved.
    let (s, v) = call(
        &base,
        &mac,
        Method::PUT,
        "/v1/models/default",
        json!({"alias": "agent/claude"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = call(&base, &mac, Method::GET, "/v1/people", Value::Null).await;
    assert_eq!(
        v["new_person"]["model"],
        json!({"alias": null, "can_chat": false})
    );

    // Someone added anyway is told Kip isn't ready, and isn't shown the owner's plan.
    let (ana_id, ana) = add(&base, &mac, json!({"name": "Ana"})).await;
    let (_, me) = call(&base, &ana, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["can_chat"], json!(false));
    let (_, me) = call(&base, &mac, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["can_chat"], Value::Null);
    let (_, list) = call(&base, &mac, Method::GET, "/v1/models", Value::Null).await;
    assert!(list.to_string().contains("agent/claude"), "{list}");
    let (_, list) = call(&base, &ana, Method::GET, "/v1/models", Value::Null).await;
    assert!(!list.to_string().contains("agent/"), "{list}");
    assert_eq!(list["default"], json!("local/coder"));

    // With a key, an everyday model of that service answers from the first message.
    st.keys.lock().unwrap().push("openrouter".into());
    let mut model = Value::Null;
    for _ in 0..200 {
        let (_, v) = call(&base, &mac, Method::GET, "/v1/people", Value::Null).await;
        model = v["new_person"]["model"].clone();
        if model["can_chat"] == json!(true) {
            assert_eq!(v["people"][1]["model"], model);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        model["alias"],
        json!("openrouter/anthropic/claude-sonnet-5")
    );
    assert_eq!(model["provider_name"], json!("OpenRouter"));
    let (_, me) = call(&base, &ana, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["can_chat"], json!(true));
    let (sam_id, sam) = add(&base, &mac, json!({"name": "Sam"})).await;
    let (s, v, conv) = message(&base, &sam, json!({"content": "Hi"})).await;
    assert_eq!(s, 202, "{v}");
    answered(&base, &sam, &conv).await;
    assert_eq!(
        st.asked.lock().unwrap().first().unwrap(),
        "openrouter anthropic/claude-sonnet-5"
    );

    // The owner picks another for them, but not one from the plan.
    let sams = format!("/v1/people/{sam_id}/model");
    let (s, v) = call(
        &base,
        &mac,
        Method::PUT,
        &sams,
        json!({"alias": "agent/claude"}),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    let (s, v) = call(
        &base,
        &mac,
        Method::PUT,
        &sams,
        json!({"alias": "openrouter/openai/gpt-5.2"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["model"]["alias"], json!("openrouter/openai/gpt-5.2"));
    let (_, list) = call(&base, &sam, Method::GET, "/v1/models", Value::Null).await;
    assert_eq!(list["default"], json!("openrouter/openai/gpt-5.2"));
    let anas = format!("/v1/people/{ana_id}/model");
    let (s, _) = call(&base, &sam, Method::PUT, &anas, json!({"alias": null})).await;
    assert_eq!(s, 403, "a family member picks nobody else's model");
    let (_, v) = call(&base, &sam, Method::GET, "/v1/people", Value::Null).await;
    assert!(v["people"][1].get("model").is_none(), "{v}");
    let bad = json!({"name": "Eve", "alias": "agent/claude"});
    let (s, _) = call(&base, &mac, Method::POST, "/v1/people", bad).await;
    assert_eq!(s, 409);
    let (_, v) = call(&base, &mac, Method::GET, "/v1/people", Value::Null).await;
    assert_eq!(v["people"].as_array().unwrap().len(), 3, "Eve isn't added");
    let (eve, _) = add(
        &base,
        &mac,
        json!({"name": "Eve", "alias": "openrouter/anthropic/claude-opus-5"}),
    )
    .await;
    let (_, v) = call(&base, &mac, Method::GET, "/v1/people", Value::Null).await;
    assert_eq!(v["people"][3]["id"], json!(eve));
    assert_eq!(
        v["people"][3]["model"]["alias"],
        json!("openrouter/anthropic/claude-opus-5")
    );

    // A family member can't choose the plan either, for a chat or for themselves.
    let (s, v) = call(
        &base,
        &sam,
        Method::PUT,
        "/v1/models/default",
        json!({"alias": "agent/claude"}),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("only for them"),
        "{v}"
    );
    let (s, v, _) = message(
        &base,
        &sam,
        json!({"content": "Hi", "alias": "agent/claude"}),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    assert!(
        st.sessions.lock().unwrap().is_empty(),
        "no run on the owner's plan"
    );

    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("shutdown hung")
        .unwrap()
        .unwrap();
}
