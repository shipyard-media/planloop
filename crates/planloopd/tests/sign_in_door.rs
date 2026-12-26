//! The Mac's loopback sign-in door passes a subscription sign-in through to exeat whole: a
//! code pasted from the browser reaches exeat, and closing the sheet with `cancel_only` stops
//! the waiting login without signing the agent out (planloop#120, kip#101).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, Uri};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// What the mock exeat was asked: method, path with query, and JSON body.
type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

async fn record(
    State(seen): State<Seen>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> impl IntoResponse {
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    seen.lock()
        .unwrap()
        .push((method.to_string(), uri.to_string(), body));
    axum::Json(json!({
        "agent": "claude",
        "methods": [{"id": "claude-subscription", "kind": "subscription", "saved": true}],
        "subscription_signed_in": true
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_door_passes_the_code_and_cancel_only_to_exeat() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let seen: Seen = Arc::default();
    let sock = root.join("exeat.sock");
    let app = Router::new()
        .route("/v1/sign-in/{*rest}", any(record))
        .route("/v1/keys/{*rest}", any(record))
        .with_state(seen.clone());
    let exeat = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move { axum::serve(exeat, app).await.unwrap() });
    std::env::set_var("EXEAT_SOCKET", &sock);

    std::fs::write(
        root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: \"mock\" }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let paths = Paths::under(root);
    let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
    let mac = Devices::new(&paths).add("This Mac", true).unwrap();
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
            tailscale: no_tailscale(root),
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

    let http = reqwest::Client::new();
    let this_mac: Value = http
        .get(format!("{base}/v1/devices/this-mac"))
        .bearer_auth(&mac.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let door = this_mac["sign_in_url"].as_str().unwrap().to_string();

    // A pasted code goes on to exeat.
    let r = http
        .post(format!("{door}/v1/coding-agents/claude/sign-in"))
        .bearer_auth(&mac.token)
        .json(&json!({"method": "claude-subscription", "code": "abc123#state"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());

    // A key and a code together is a mistake, and nothing reaches exeat.
    let r = http
        .post(format!("{door}/v1/coding-agents/claude/sign-in"))
        .bearer_auth(&mac.token)
        .json(&json!({"method": "claude-subscription", "code": "abc", "value": "sk-x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // A code with a line break is refused before exeat.
    let r = http
        .post(format!("{door}/v1/coding-agents/claude/sign-in"))
        .bearer_auth(&mac.token)
        .json(&json!({"method": "claude-subscription", "code": "abc\ndef"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // A blank code, or one longer than exeat takes, is refused before exeat.
    for code in ["   ".to_string(), "a".repeat(4097)] {
        let r = http
            .post(format!("{door}/v1/coding-agents/claude/sign-in"))
            .bearer_auth(&mac.token)
            .json(&json!({"method": "claude-subscription", "code": code}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }

    // A `cancel_only` that isn't true or false is refused, never read as a sign-out.
    for query in ["cancel_only=TRUE", "cancel_only=%74rue", "cancel_only"] {
        let r = http
            .delete(format!(
                "{door}/v1/coding-agents/claude/sign-in/claude-subscription?{query}"
            ))
            .bearer_auth(&mac.token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{query}");
    }

    // `cancel_only=1` counts too.
    let r = http
        .delete(format!(
            "{door}/v1/coding-agents/claude/sign-in/claude-subscription?cancel_only=1"
        ))
        .bearer_auth(&mac.token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());

    // Closing the sheet stops the login and keeps the saved sign-in.
    let r = http
        .delete(format!(
            "{door}/v1/coding-agents/claude/sign-in/claude-subscription?cancel_only=true"
        ))
        .bearer_auth(&mac.token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());

    // Signing out is still a plain DELETE.
    let r = http
        .delete(format!(
            "{door}/v1/coding-agents/claude/sign-in/claude-subscription"
        ))
        .bearer_auth(&mac.token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());

    let seen = seen.lock().unwrap().clone();
    let asked: Vec<(String, String, Value)> = seen;
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert_eq!(asked[0].0, "POST");
    assert_eq!(asked[0].1, "/v1/sign-in/claude");
    assert_eq!(
        asked[0].2,
        json!({"method": "claude-subscription", "code": "abc123#state"})
    );
    for cancel in &asked[1..3] {
        assert_eq!(cancel.0, "DELETE");
        assert_eq!(
            cancel.1,
            "/v1/sign-in/claude/claude-subscription?cancel_only=true"
        );
    }
    assert_eq!(asked[3].0, "DELETE");
    assert_eq!(asked[3].1, "/v1/sign-in/claude/claude-subscription");

    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

fn no_tailscale(dir: &Path) -> Tailscale {
    Tailscale {
        cli: Some(dir.join("no-tailscale-here")),
    }
}
