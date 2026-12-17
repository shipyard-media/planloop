//! The network listener (`PLANLOOP_LISTEN`) that the native apps use: the socket's routes on a
//! TCP address, behind a bearer token. A mock OpenAI-compatible model on 127.0.0.1 answers.

use std::convert::Infallible;
use std::path::Path;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use futures_util::{stream, StreamExt};
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

async fn completions(_body: Bytes) -> Response {
    let delta = |s: &str| json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":s},"finish_reason":null}]});
    let mut chunks: Vec<Result<Bytes, Infallible>> = [
        delta("Low tide"),
        delta(" is at"),
        delta(" 6:40."),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":4,"total_tokens":13}}),
    ]
    .into_iter()
    .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
    .collect();
    chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

async fn start_mock() -> String {
    let app = Router::new().route("/v1/chat/completions", post(completions));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{port}/v1")
}

struct Daemon {
    base: String,
    token: String,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        let model = start_mock().await;
        std::fs::write(
            root.join("config.yaml"),
            format!("schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"{model}\", model: \"mock\" }}\n"),
        )
        .unwrap();
        let paths = Paths::under(root);
        let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
        let listener = tokio::net::TcpListener::bind(remote.addr).await.unwrap();
        let base = Remote::base_url(listener.local_addr().unwrap());
        let sock = paths.socket.clone();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve_with(
            ServeOptions { paths, home: None },
            Some(RemoteListener {
                listener,
                token: remote.token.clone(),
            }),
            async move {
                let _ = rx.await;
            },
        ));
        for _ in 0..2400 {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sock.exists(), "planloopd did not start");
        Daemon {
            base,
            token: remote.token,
            stop: Some(tx),
            handle,
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), &mut self.handle)
            .await
            .expect("shutdown hung")
            .unwrap()
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_route_needs_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let http = reqwest::Client::new();
    for path in [
        "/v1/health",
        "/v1/conversations",
        "/v1/approvals",
        "/v1/events",
        "/nope",
    ] {
        let r = http.get(format!("{}{path}", d.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} without a token");
        assert!(r.headers().contains_key("www-authenticate"));
        let r = http
            .get(format!("{}{path}", d.base))
            .bearer_auth("0".repeat(64))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{path} with a wrong token");
        let body: Value = r.json().await.unwrap();
        assert!(body["error"].as_str().unwrap().contains("token"));
    }
    let r = http
        .post(format!("{}/v1/approvals/tc_x/approve", d.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "a decision without a token");

    let h: Value = d
        .req(reqwest::Method::GET, "/v1/health")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["name"], "planloop");
    assert!(h["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("history")));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_streams_and_its_history_reads_back_over_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    let conv: Value = d
        .req(reqwest::Method::POST, "/v1/conversations")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv = conv["id"].as_str().unwrap().to_string();

    // Subscribe before posting, as the apps do: the stream opens with `: connected`.
    let events = d
        .req(reqwest::Method::GET, &format!("/v1/events?conv={conv}"))
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200);
    let mut body = events.bytes_stream();
    let mut seen = String::new();
    while !seen.contains(": connected") {
        let chunk = tokio::time::timeout(Duration::from_secs(10), body.next())
            .await
            .expect("no hello")
            .unwrap()
            .unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    let posted = d
        .req(
            reqwest::Method::POST,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .json(&json!({"content": "When is low tide?"}))
        .send()
        .await
        .unwrap();
    assert_eq!(posted.status(), 202);
    let run = posted.json::<Value>().await.unwrap()["run"]
        .as_str()
        .unwrap()
        .to_string();

    // Read events until the run ends.
    let mut deltas = String::new();
    let mut final_text = None;
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    'read: loop {
        let chunk = tokio::time::timeout_at(deadline, body.next())
            .await
            .expect("run did not end")
            .unwrap()
            .unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(i) = buf.find("\n\n") {
            let frame: String = buf.drain(..i + 2).collect();
            for line in frame.lines() {
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                let ev: Value = serde_json::from_str(data).unwrap();
                assert_eq!(ev_conv(&ev), Some(conv.as_str()), "{ev}");
                match ev["type"].as_str() {
                    Some("message") if ev["delta"].is_string() => {
                        deltas.push_str(ev["delta"].as_str().unwrap())
                    }
                    Some("message") => final_text = ev["content"].as_str().map(str::to_string),
                    Some("run") if ev["run"]["state"] != "running" => {
                        assert_eq!(ev["run"]["state"], "success", "{ev}");
                        break 'read;
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(deltas, "Low tide is at 6:40.");
    assert_eq!(final_text.as_deref(), Some("Low tide is at 6:40."));

    let history: Value = d
        .req(
            reqwest::Method::GET,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msgs = history["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2, "{history}");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"], "When is low tide?");
    assert_eq!(msgs[0]["run"], run.as_str());
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"], "Low tide is at 6:40.");
    assert!(msgs[0]["seq"].as_u64().unwrap() < msgs[1]["seq"].as_u64().unwrap());
    assert!(history.get("active_run").is_none(), "{history}");

    let r = d
        .req(
            reqwest::Method::GET,
            "/v1/conversations/conv_01NOPE0000000000000000000/messages",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = d
        .req(reqwest::Method::GET, "/v1/conversations/../messages")
        .send()
        .await
        .unwrap();
    assert!(r.status().is_client_error());

    // Decisions reach the same approval routes as the socket's.
    let r = d
        .req(reqwest::Method::POST, "/v1/approvals/tc_nothing/approve")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    d.stop().await;
}

fn ev_conv(ev: &Value) -> Option<&str> {
    ev["conv"].as_str().or_else(|| ev["run"]["conv"].as_str())
}
