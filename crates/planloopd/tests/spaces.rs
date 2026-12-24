//! Family spaces: a second person on the Mac gets a planloopd of their own, and their devices
//! are served only from it. One person's devices never see another's conversations, devices or
//! live events, and only the owner's Mac adds or removes people.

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
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::oneshot;

async fn completions(_body: Bytes) -> Response {
    let delta = |s: &str| json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":s},"finish_reason":null}]});
    let mut chunks: Vec<Result<Bytes, Infallible>> = [
        delta("Hello there."),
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

fn setup_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("EXEAT_SOCKET").is_none() {
            let sock = std::env::temp_dir().join(format!(
                "planloop-tests-no-exeat-{}.sock",
                std::process::id()
            ));
            std::env::set_var("EXEAT_SOCKET", sock);
        }
        std::env::set_var(planloopd::spaces::BIN_ENV, env!("CARGO_BIN_EXE_planloopd"));
    });
}

struct Daemon {
    base: String,
    mac: String,
    paths: Paths,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        setup_env();
        let model = start_mock().await;
        std::fs::write(
            root.join("config.yaml"),
            format!("schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"{model}\", model: \"mock\" }}\nconversations:\n  auto_title: false\n"),
        )
        .unwrap();
        let paths = Paths::under(root);
        let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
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
                tailscale: Tailscale {
                    cli: Some(root.join("no-tailscale-here")),
                },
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
            mac: mac.token,
            paths,
            stop: Some(tx),
            handle,
        }
    }

    fn req(&self, token: &str, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
    }

    async fn json(&self, token: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
        let r = self
            .req(token, method, path)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(20), &mut self.handle)
            .await
            .expect("shutdown hung")
            .unwrap()
            .unwrap();
    }
}

/// Posts a message and waits for its run to end, reading the conversation back.
async fn chat(d: &Daemon, token: &str, text: &str) -> String {
    let (s, conv) = d
        .json(token, Method::POST, "/v1/conversations", json!({}))
        .await;
    assert_eq!(s, 201, "{conv}");
    let conv = conv["id"].as_str().unwrap().to_string();
    let (s, _) = d
        .json(
            token,
            Method::POST,
            &format!("/v1/conversations/{conv}/messages"),
            json!({"content": text}),
        )
        .await;
    assert_eq!(s, 202);
    for _ in 0..400 {
        let (_, c) = d
            .json(
                token,
                Method::GET,
                &format!("/v1/conversations/{conv}/messages"),
                Value::Null,
            )
            .await;
        if c.to_string().contains("Hello there.") {
            return conv;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the run in {conv} did not finish");
}

fn conv_ids(list: &Value) -> Vec<String> {
    list["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_family_member_gets_a_space_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    // The owner's Mac adds Sam, and gets a code for Sam's first device.
    let (s, added) = d
        .json(&d.mac, Method::POST, "/v1/people", json!({"name": "Sam"}))
        .await;
    assert_eq!(s, 201, "{added}");
    let sam_id = added["person"]["id"].as_str().unwrap().to_string();
    let code = added["person"]["pairing"]["code"].as_str().unwrap();
    assert!(added["person"]["pairing"]["local_url"]
        .as_str()
        .unwrap()
        .starts_with("http://127.0.0.1:"));
    let (s, paired) = d
        .json(
            "",
            Method::POST,
            "/v1/pair",
            json!({"code": code, "name": "Sam's Mac"}),
        )
        .await;
    assert_eq!(s, 201, "{paired}");
    assert_eq!(paired["device"]["person"], json!(sam_id));
    let sam = paired["token"].as_str().unwrap().to_string();

    let (_, me) = d.json(&sam, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["person"]["id"], json!(sam_id));
    assert_eq!(me["person"]["name"], json!("Sam"));
    assert_eq!(me["person"]["owner"], json!(false));
    let (_, me) = d.json(&d.mac, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["person"]["owner"], json!(true));

    // Each person's conversations are theirs alone.
    let todds = chat(&d, &d.mac, "Hi, it's Todd").await;
    let sams = chat(&d, &sam, "Hi, it's Sam").await;
    let (_, mine) = d
        .json(&d.mac, Method::GET, "/v1/conversations", Value::Null)
        .await;
    assert_eq!(conv_ids(&mine), vec![todds.clone()]);
    let (_, hers) = d
        .json(&sam, Method::GET, "/v1/conversations", Value::Null)
        .await;
    assert_eq!(conv_ids(&hers), vec![sams.clone()]);
    let (s, _) = d
        .json(
            &sam,
            Method::GET,
            &format!("/v1/conversations/{todds}/messages"),
            Value::Null,
        )
        .await;
    assert_eq!(s, 404, "Sam must not reach Todd's conversation");
    let (s, _) = d
        .json(
            &d.mac,
            Method::GET,
            &format!("/v1/conversations/{sams}/messages"),
            Value::Null,
        )
        .await;
    assert_eq!(
        s, 404,
        "Todd's devices must not reach Sam's conversation either"
    );
    // On disk, Sam's space is a folder of its own.
    let space = d.paths.home.join("people").join(&sam_id);
    assert!(space.join("sessions").join(&sams).exists());
    assert!(!d.paths.sessions().join(&sams).exists());

    // Sam sees and manages only Sam's devices, and can't add people.
    let (_, devs) = d.json(&sam, Method::GET, "/v1/devices", Value::Null).await;
    let names: Vec<&str> = devs["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Sam's Mac"]);
    let (_, all) = d
        .json(&d.mac, Method::GET, "/v1/devices", Value::Null)
        .await;
    assert_eq!(all["devices"].as_array().unwrap().len(), 2);
    let mac_id = all["devices"][0]["id"].as_str().unwrap().to_string();
    let (s, _) = d
        .json(
            &sam,
            Method::DELETE,
            &format!("/v1/devices/{mac_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, 404, "Sam can't remove the owner's Mac");
    let (s, _) = d
        .json(&sam, Method::POST, "/v1/people", json!({"name": "Eve"}))
        .await;
    assert_eq!(s, 403);
    // Sam's phone pairs into Sam's space.
    let (s, code) = d
        .json(
            &sam,
            Method::POST,
            "/v1/devices/pairing",
            json!({"person": "owner"}),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(
        code["person"],
        json!(sam_id),
        "a member can't pair into the owner's space"
    );

    // Nobody but the owner's Mac makes an admin code.
    let (s, _) = d
        .json(
            &sam,
            Method::POST,
            "/v1/devices/pairing",
            json!({"admin": true}),
        )
        .await;
    assert_eq!(s, 403, "a member can't make an admin device");

    // When Kip runs in a Mac login of its own, the person who set it up pairs Kip in their own
    // Mac login as an admin device, and their phone as an ordinary one. Both manage people.
    let (s, code) = d
        .json(
            &d.mac,
            Method::POST,
            "/v1/devices/pairing",
            json!({"admin": true}),
        )
        .await;
    assert_eq!(s, 201, "{code}");
    assert_eq!(code["person"], json!("owner"));
    let (_, todds_login) = d
        .json(
            "",
            Method::POST,
            "/v1/pair",
            json!({"code": code["code"], "name": "Todd's Mac login"}),
        )
        .await;
    assert_eq!(todds_login["device"]["admin"], json!(true));
    let todds_login = todds_login["token"].as_str().unwrap().to_string();
    let (_, code) = d
        .json(&d.mac, Method::POST, "/v1/devices/pairing", json!({}))
        .await;
    let (_, phone) = d
        .json(
            "",
            Method::POST,
            "/v1/pair",
            json!({"code": code["code"], "name": "Todd's iPhone"}),
        )
        .await;
    assert_ne!(phone["device"]["admin"], json!(true));
    let phone = phone["token"].as_str().unwrap().to_string();
    for token in [&todds_login, &phone] {
        let (_, me) = d.json(token, Method::GET, "/v1/me", Value::Null).await;
        assert_eq!(me["manages_people"], json!(true), "{me}");
    }
    let (_, me) = d.json(&sam, Method::GET, "/v1/me", Value::Null).await;
    assert_eq!(me["manages_people"], json!(false));
    let (s, eve) = d
        .json(&phone, Method::POST, "/v1/people", json!({"name": "Eve"}))
        .await;
    assert_eq!(s, 201, "the owner's phone adds people: {eve}");
    let eve_id = eve["person"]["id"].as_str().unwrap().to_string();
    let r = d
        .req(
            &todds_login,
            Method::DELETE,
            &format!("/v1/people/{eve_id}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204, "the owner's own login removes people");
    let (s, _) = d
        .json(
            &phone,
            Method::POST,
            "/v1/devices/pairing",
            json!({"admin": true}),
        )
        .await;
    assert_eq!(s, 403, "a phone never makes an admin device");

    // Connectors, and signing in to one, are the owner's alone. The owner's phone gets as far as
    // exeat, which isn't running here.
    let back = json!({"redirect_uri": "http://localhost:50000/callback"});
    for (method, path) in [
        (Method::GET, "/v1/connections/mcp"),
        (Method::POST, "/v1/connections/mcp/notion/sign-in"),
        (Method::POST, "/v1/connections/mcp/notion/sign-in/finish"),
        (Method::DELETE, "/v1/connections/mcp/notion"),
    ] {
        let (s, v) = d.json(&sam, method.clone(), path, back.clone()).await;
        assert_eq!(s, 403, "{method} {path}: {v}");
        let (s, v) = d.json(&phone, method.clone(), path, back.clone()).await;
        assert_eq!(s, 503, "{method} {path}: {v}");
    }

    // Everyone can see who's on the Mac, by name.
    let (_, people) = d.json(&sam, Method::GET, "/v1/people", Value::Null).await;
    assert_eq!(people["people"].as_array().unwrap().len(), 2);
    assert_eq!(people["people"][1]["me"], json!(true));

    // Removing Sam ends Sam's devices at once; Sam's files stay.
    let r = d
        .req(&d.mac, Method::DELETE, &format!("/v1/people/{sam_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let (s, _) = d
        .json(&sam, Method::GET, "/v1/conversations", Value::Null)
        .await;
    assert_eq!(s, 401);
    assert!(space.join("sessions").join(&sams).exists());

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_members_event_stream_never_carries_the_owners_events() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let (_, added) = d
        .json(&d.mac, Method::POST, "/v1/people", json!({"name": "Sam"}))
        .await;
    let code = added["person"]["pairing"]["code"].as_str().unwrap();
    let (_, paired) = d
        .json(
            "",
            Method::POST,
            "/v1/pair",
            json!({"code": code, "name": "Sam's iPhone"}),
        )
        .await;
    let sam = paired["token"].as_str().unwrap().to_string();

    let events = d.req(&sam, Method::GET, "/v1/events").send().await.unwrap();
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
    let todds = chat(&d, &d.mac, "Something private").await;
    // Give any stray event time to arrive.
    let _ = tokio::time::timeout(Duration::from_millis(800), async {
        while let Some(Ok(chunk)) = body.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await;
    assert!(
        !seen.contains(&todds),
        "Sam's stream carried Todd's conversation"
    );
    assert!(!seen.contains("Something private"));
    assert!(!seen.contains("Hello there."));
    drop(body);
    d.stop().await;
}
