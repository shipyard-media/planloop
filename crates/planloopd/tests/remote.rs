//! The network listener (`PLANLOOP_LISTEN`) that the native apps use: the socket's routes on a
//! TCP address, behind each paired device's token. A mock OpenAI-compatible model on 127.0.0.1
//! answers.

use std::convert::Infallible;
use std::path::Path;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use futures_util::{stream, StreamExt};
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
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
    paths: Paths,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        Daemon::start_with(root, no_tailscale(root)).await
    }

    async fn start_with(root: &Path, tailscale: Tailscale) -> Daemon {
        no_real_exeat();
        let model = start_mock().await;
        std::fs::write(
            root.join("config.yaml"),
            format!("schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"{model}\", model: \"mock\" }}\nconversations:\n  auto_title: false\n"),
        )
        .unwrap();
        let paths = Paths::under(root);
        let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
        // The Mac app adds itself as an admin device; a phone pairs with a code.
        let mac = Devices::new(&paths).add("This Mac", true).unwrap();
        let listener = tokio::net::TcpListener::bind(remote.addr).await.unwrap();
        let base = Remote::base_url(listener.local_addr().unwrap());
        let sock = paths.socket.clone();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve_with(
            ServeOptions {
                paths: paths.clone(),
                home: None,
            },
            Some(RemoteListener {
                listener,
                public_url: None,
                tailscale,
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
            token: mac.token,
            paths,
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
        assert_eq!(body["code"], "unpaired");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_pairs_with_a_code_and_can_be_removed_alone() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start_with(dir.path(), fake_tailscale(dir.path(), true)).await;
    serve_port(dir.path(), &d);
    let http = reqwest::Client::new();

    // The Mac (an admin device) makes a pairing code; the link points at the https address
    // Tailscale serves in front of the listener, never at 127.0.0.1.
    let made = d
        .req(reqwest::Method::POST, "/v1/devices/pairing")
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201);
    let made: Value = made.json().await.unwrap();
    let code = made["code"].as_str().unwrap().to_string();
    assert_eq!(made["url"], "https://todds-mac.tail1234.ts.net");
    assert!(made["link"]
        .as_str()
        .unwrap()
        .starts_with("kip://pair?url=https%3A%2F%2Ftodds-mac.tail1234.ts.net&code="));
    assert!(made["link"]
        .as_str()
        .unwrap()
        .ends_with(&format!("&code={code}")));

    // A wrong code gets nothing; /v1/pair needs no token.
    let r = http
        .post(format!("{}/v1/pair", d.base))
        .json(&json!({"code": "0".repeat(32), "name": "Mallory"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "bad_code");

    let paired = |name: &'static str, code: String| {
        let http = http.clone();
        let base = d.base.clone();
        async move {
            http.post(format!("{base}/v1/pair"))
                .json(&json!({"code": code, "name": name}))
                .send()
                .await
                .unwrap()
        }
    };
    let r = paired("Todd's iPhone", code.clone()).await;
    assert_eq!(r.status(), 201);
    let phone: Value = r.json().await.unwrap();
    let phone_token = phone["token"].as_str().unwrap().to_string();
    let phone_id = phone["device"]["id"].as_str().unwrap().to_string();
    assert_eq!(phone["device"]["name"], "Todd's iPhone");
    assert_eq!(phone["device"]["admin"], false);
    assert_eq!(
        paired("again", code).await.status(),
        401,
        "a code works once"
    );

    // The phone can use the agent, but not manage devices.
    let r = http
        .get(format!("{}/v1/conversations", d.base))
        .bearer_auth(&phone_token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    for (method, path) in [
        (reqwest::Method::GET, "/v1/devices"),
        (reqwest::Method::POST, "/v1/devices/pairing"),
        (reqwest::Method::POST, "/v1/devices/pairing/tailscale"),
        (reqwest::Method::DELETE, "/v1/devices/dev_x"),
        (reqwest::Method::POST, "/v1/coding-agents"),
        (reqwest::Method::POST, "/v1/coding-agents/opencode/update"),
        (reqwest::Method::DELETE, "/v1/coding-agents/opencode"),
    ] {
        let r = http
            .request(method, format!("{}{path}", d.base))
            .bearer_auth(&phone_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        assert_eq!(r.json::<Value>().await.unwrap()["code"], "not_admin");
    }

    // The Mac lists both, removes the phone, and the phone is out at once.
    let list: Value = d
        .req(reqwest::Method::GET, "/v1/devices")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<_> = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["This Mac", "Todd's iPhone"]);
    let current: Vec<_> = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["current"].as_bool().unwrap())
        .collect();
    assert_eq!(current, vec![true, false], "the Mac is the one asking");
    assert!(!list.to_string().contains(&phone_token));

    // The phone has its event stream open when it's removed.
    let events = http
        .get(format!("{}/v1/events", d.base))
        .bearer_auth(&phone_token)
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200);
    let mut phone_stream = events.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(10), phone_stream.next())
        .await
        .expect("the stream opens");
    assert!(first.is_some());

    let r = d
        .req(reqwest::Method::DELETE, &format!("/v1/devices/{phone_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = http
        .get(format!("{}/v1/conversations", d.base))
        .bearer_auth(&phone_token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // Its open stream ends too, within a few seconds, without waiting for its next request.
    let ended = tokio::time::timeout(
        planloopd::remote::STREAM_RECHECK + Duration::from_secs(5),
        async {
            while let Some(chunk) = phone_stream.next().await {
                if chunk.is_err() {
                    break;
                }
            }
        },
    )
    .await;
    assert!(ended.is_ok(), "the removed phone's event stream should end");
    // The Mac still works.
    assert_eq!(
        d.req(reqwest::Method::GET, "/v1/health")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // A device the CLI adds while the daemon runs works straight away.
    let tablet = Devices::new(&d.paths).add("iPad", false).unwrap();
    let r = http
        .get(format!("{}/v1/health", d.base))
        .bearer_auth(&tablet.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_paired_with_the_old_shared_token_keeps_working() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let old = planloopd::remote::create_legacy_token(&d.paths).unwrap();
    let r = reqwest::Client::new()
        .get(format!("{}/v1/devices", d.base))
        .bearer_auth(&old)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let list: Value = r.json().await.unwrap();
    assert_eq!(list["devices"][0]["id"], "dev_legacy");
    d.stop().await;
}

/// A stand-in for the Tailscale CLI: `status --json` says it runs, with HTTPS on when `https`;
/// `serve status --json` shows what `serve --bg <port>` set up (`serve_port` does the same).
fn fake_tailscale(dir: &Path, https: bool) -> Tailscale {
    let bin = dir.join("fake-tailscale");
    std::fs::create_dir_all(&bin).unwrap();
    let certs = if https {
        "[\"todds-mac.tail1234.ts.net\"]"
    } else {
        "null"
    };
    std::fs::write(
        bin.join("status.json"),
        format!("{{\"BackendState\":\"Running\",\"Self\":{{\"DNSName\":\"todds-mac.tail1234.ts.net.\"}},\"CertDomains\":{certs}}}"),
    )
    .unwrap();
    let script = bin.join("tailscale");
    std::fs::write(
        &script,
        r#"#!/bin/sh
d=$(dirname "$0")
serve() {
  printf '{"TCP":{"443":{"HTTPS":true}},"Web":{"todds-mac.tail1234.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:%s"}}}}}' "$1"
}
case "$1 $2" in
  "status --json") cat "$d/status.json" ;;
  "serve status")
    if [ -f "$d/serving" ]; then serve "$(cat "$d/serving")"; else echo '{}'; fi ;;
  "serve --bg") echo "$3" > "$d/serving"; echo "Available within your tailnet" ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    Tailscale { cli: Some(script) }
}

/// As if `tailscale serve --bg <port>` had already been run for this daemon.
fn serve_port(dir: &Path, d: &Daemon) {
    let port = d.base.rsplit(':').next().unwrap();
    std::fs::write(dir.join("fake-tailscale/serving"), port).unwrap();
}

/// A Tailscale CLI that isn't there.
fn no_tailscale(dir: &Path) -> Tailscale {
    Tailscale {
        cli: Some(dir.join("no-tailscale-here")),
    }
}

async fn new_code(d: &Daemon) -> Value {
    let r = d
        .req(reqwest::Method::POST, "/v1/devices/pairing")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    r.json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loopback_listener_without_tailscale_gives_no_link() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let made = new_code(&d).await;
    assert!(made["code"].is_string());
    assert!(made["link"].is_null(), "{made}");
    assert!(made["url"].is_null(), "{made}");
    assert_eq!(made["problem"]["code"], "tailscale_missing");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tailscale_with_https_off_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start_with(dir.path(), fake_tailscale(dir.path(), false)).await;
    let made = new_code(&d).await;
    assert!(made["link"].is_null(), "{made}");
    assert_eq!(made["problem"]["code"], "tailscale_https_off");
    // Setting up serve can't fix that, so it isn't tried.
    let r = d
        .req(reqwest::Method::POST, "/v1/devices/pairing/tailscale")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "tailscale_https_off"
    );
    assert!(!dir.path().join("fake-tailscale/serving").exists());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mac_can_have_tailscale_serve_its_port() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start_with(dir.path(), fake_tailscale(dir.path(), true)).await;
    let made = new_code(&d).await;
    assert_eq!(made["problem"]["code"], "tailscale_not_serving", "{made}");

    // A phone may not do this: it's a device route.
    let code = made["code"].as_str().unwrap();
    let phone: Value = reqwest::Client::new()
        .post(format!("{}/v1/pair", d.base))
        .json(&json!({"code": code, "name": "Todd's iPhone"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r = reqwest::Client::new()
        .post(format!("{}/v1/devices/pairing/tailscale", d.base))
        .bearer_auth(phone["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert!(!dir.path().join("fake-tailscale/serving").exists());

    let r = d
        .req(reqwest::Method::POST, "/v1/devices/pairing/tailscale")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap()["url"],
        "https://todds-mac.tail1234.ts.net"
    );
    let port = d.base.rsplit(':').next().unwrap().to_string();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("fake-tailscale/serving"))
            .unwrap()
            .trim(),
        port
    );
    let made = new_code(&d).await;
    assert!(made["problem"].is_null(), "{made}");
    assert!(made["link"]
        .as_str()
        .unwrap()
        .starts_with("kip://pair?url=https%3A%2F%2Ftodds-mac.tail1234.ts.net&code="));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_uploads_a_photo_and_downloads_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let made: Value = d
        .req(reqwest::Method::POST, "/v1/conversations")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv = made["id"].as_str().unwrap().to_string();
    let jpeg: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
    let path = format!("/v1/conversations/{conv}/attachments?name=Beach%20day.jpg");

    let r = reqwest::Client::new()
        .post(format!("{}{path}", d.base))
        .header("content-type", "image/jpeg")
        .body(jpeg.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "an upload without a token");

    let r = d
        .req(reqwest::Method::POST, &path)
        .header("content-type", "image/jpeg")
        .body(jpeg.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let att: Value = r.json().await.unwrap();
    assert_eq!(att["name"], "Beach day.jpg");
    assert_eq!(att["kind"], "image");

    let r = d
        .req(
            reqwest::Method::GET,
            &format!(
                "/v1/conversations/{conv}/attachments/{}",
                att["id"].as_str().unwrap()
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    assert_eq!(r.bytes().await.unwrap().as_ref(), jpeg);
    assert!(d.paths.conv_dir(&conv).join("attachments").is_dir());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_go_only_through_the_macs_loopback_door() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let http = reqwest::Client::new();
    let phone = Devices::new(&d.paths).add("Phone", false).unwrap();
    let key = "xai-test-key-never-echoed-1234";

    // The network listener never serves sign-in, not even to the Mac's own admin token: a
    // proxy in front would make a phone's request look like the Mac's.
    for (method, path) in [
        (reqwest::Method::GET, "/v1/coding-agents/grok/sign-in"),
        (reqwest::Method::POST, "/v1/coding-agents/grok/sign-in"),
        (
            reqwest::Method::DELETE,
            "/v1/coding-agents/grok/sign-in/xai",
        ),
        (reqwest::Method::PUT, "/v1/keys/openrouter"),
        (reqwest::Method::DELETE, "/v1/keys/openrouter"),
    ] {
        let r = d
            .req(method, path)
            .json(&json!({"method": "xai", "value": key}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        let body = r.text().await.unwrap();
        assert!(body.contains("mac_only"), "{body}");
        assert!(!body.contains(key));
    }

    // The Mac's admin device learns the door; a phone doesn't.
    let r = http
        .get(format!("{}/v1/devices/this-mac", d.base))
        .bearer_auth(&phone.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let mac: Value = d
        .req(reqwest::Method::GET, "/v1/devices/this-mac")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let door = mac["sign_in_url"].as_str().unwrap().to_string();
    assert!(door.starts_with("http://127.0.0.1:"), "{door}");
    assert_ne!(door, d.base);

    let post = |token: Option<String>| {
        let http = http.clone();
        let door = door.clone();
        async move {
            let mut r = http
                .post(format!("{door}/v1/coding-agents/grok/sign-in"))
                .json(&json!({"method": "xai", "value": key}));
            if let Some(t) = token {
                r = r.bearer_auth(t);
            }
            r.send().await.unwrap()
        }
    };
    assert_eq!(post(None).await.status(), 401);
    let r = post(Some(phone.token.clone())).await;
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "mac_only");
    // The Mac gets through the door, and finds no exeat: this test never reaches a real one.
    let r = post(Some(d.token.clone())).await;
    assert_eq!(r.status(), 503);
    assert!(!r.text().await.unwrap().contains(key));

    // A service's key goes through the same door, with no coding agent named.
    let put = |token: String| {
        http.put(format!("{door}/v1/keys/openrouter"))
            .bearer_auth(token)
            .json(&json!({ "value": key }))
            .send()
    };
    let r = put(phone.token.clone()).await.unwrap();
    assert_eq!(r.status(), 403);
    let r = put(d.token.clone()).await.unwrap();
    assert_eq!(r.status(), 503);
    assert!(!r.text().await.unwrap().contains(key));
    // A phone may ask which services have a key; it gets past the gate to the same answer.
    let r = http
        .get(format!("{}/v1/keys", d.base))
        .bearer_auth(&phone.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);

    // The door serves sign-ins and keys, and nothing else.
    let r = http
        .get(format!("{door}/v1/conversations"))
        .bearer_auth(&d.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    d.stop().await;
}

/// Never the real exeat on this computer: unless a test has already pointed `EXEAT_SOCKET` at
/// its own mock, it points at a socket that doesn't exist, so no test here can reach a running
/// exeat daemon (and hand it a test key) through `~/.exeat/exeat.sock`.
fn no_real_exeat() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("EXEAT_SOCKET").is_none() {
            let sock = std::env::temp_dir().join(format!(
                "planloop-tests-no-exeat-{}.sock",
                std::process::id()
            ));
            std::env::set_var("EXEAT_SOCKET", sock);
        }
    });
}
