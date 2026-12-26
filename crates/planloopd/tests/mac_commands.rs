//! `mac.run` from the message to the command and back (shipyard-media/kip#226): the real daemon,
//! a family member's real space, and the real `planloopd run-on-this-mac`. Only Kip for Mac is a
//! stand-in: it keeps asking for work and starts the runner, as the app does.

use std::convert::Infallible;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloopd::devices::Devices;
use planloopd::mac_command::{login_proof, read_login_key, Allowance, ChatOk};
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// "RUN {args}" from the person becomes a call of `mac__run` with those arguments; whatever
/// comes back from it is the reply. Without the tool, the reply says so.
async fn completions(body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap();
    let last = req["messages"].as_array().unwrap().last().unwrap().clone();
    let text = last["content"].as_str().unwrap_or("").to_string();
    let has = req["tools"].to_string().contains("mac__run");
    let choice = |delta: Value, end: Option<&str>| json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":end}]});
    let mut chunks = Vec::new();
    match text.rfind("RUN ") {
        Some(at) if last["role"] == "user" && has => {
            let args = text[at + 4..].lines().next().unwrap().to_string();
            chunks.push(choice(json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mac__run","arguments":args}}]}), None));
            chunks.push(choice(json!({}), Some("tool_calls")));
        }
        _ => {
            let say = if last["role"] == "tool" {
                format!("SAW {text}")
            } else {
                format!("PLAIN has_tool={has}")
            };
            chunks.push(choice(json!({ "content": say }), None));
            chunks.push(choice(json!({}), Some("stop")));
        }
    }
    chunks.push(
        json!({"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":4,"total_tokens":13}}),
    );
    let mut out: Vec<Result<Bytes, Infallible>> = chunks
        .into_iter()
        .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
        .collect();
    out.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(out)))
        .unwrap()
}

const BIN: &str = env!("CARGO_BIN_EXE_planloopd");

fn setup_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sock = std::env::temp_dir().join(format!("no-exeat-{}.sock", std::process::id()));
        std::env::set_var("EXEAT_SOCKET", sock);
        std::env::set_var(planloopd::spaces::BIN_ENV, BIN);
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
        let app = Router::new().route("/v1/chat/completions", post(completions));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = format!("http://127.0.0.1:{}/v1", l.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        std::fs::write(
            root.join("config.yaml"),
            format!("schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"{model}\", model: \"mock\" }}\nconversations:\n  auto_title: false\n"),
        )
        .unwrap();
        let paths = Paths::under(root);
        let mac = Devices::new(&paths).add("This Mac", true).unwrap();
        let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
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
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Daemon {
            base,
            mac: mac.token,
            paths,
            stop: Some(tx),
            handle,
        }
    }

    async fn call(&self, token: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        call(&self.base, token, method, path, body).await
    }

    /// Sam joins, with a phone: the phone's token.
    async fn add_sam(&self) -> (String, String) {
        let (s, v) = self
            .call(&self.mac, "POST", "/v1/people", json!({"name": "Sam"}))
            .await;
        assert_eq!(s, 201, "{v}");
        let code = v["person"]["pairing"]["code"].as_str().unwrap();
        let (_, phone) = self
            .call(
                "",
                "POST",
                "/v1/pair",
                json!({"code": code, "name": "Sam's iPhone"}),
            )
            .await;
        let phone = phone["token"].as_str().unwrap().to_string();
        // Sam's own Kip for Mac pairs through their phone.
        let (_, v) = self
            .call(&phone, "POST", "/v1/devices/pairing", json!({}))
            .await;
        let (_, m) = self
            .call(
                "",
                "POST",
                "/v1/pair",
                json!({"code": v["code"], "name": "Sam's Mac"}),
            )
            .await;
        (phone, m["token"].as_str().unwrap().to_string())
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

async fn call(base: &str, token: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .request(method.parse().unwrap(), format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// What Kip for Mac keeps in one login.
#[derive(Clone)]
struct App {
    runner: &'static str,
    home: PathBuf,
    login_key: Option<PathBuf>,
    linked: Value,
    allowed_here: Arc<Mutex<Value>>,
    commands: bool,
    asks: Option<&'static str>,
}

impl App {
    fn new(runner: &'static str, home: &Path) -> App {
        std::fs::create_dir_all(home).unwrap();
        App {
            runner,
            home: home.canonicalize().unwrap(),
            login_key: None,
            linked: json!([]),
            allowed_here: Arc::default(),
            commands: true,
            asks: None,
        }
    }

    /// Opens Kip there: it asks for work and does it until the task is dropped.
    fn open(&self, d: &Daemon, token: &str) -> tokio::task::JoinHandle<()> {
        let (app, base, token) = (self.clone(), d.base.clone(), token.to_string());
        let mut hello =
            json!({"runner": app.runner, "name": "Studio", "login": "x", "commands": app.commands});
        if let Some(asks) = app.asks {
            hello["asks"] = json!(asks);
        }
        if let Some(key) = app.login_key.as_deref().and_then(read_login_key) {
            hello["login_proof"] = json!(login_proof(&key, app.runner));
        }
        tokio::spawn(async move {
            let running: Arc<Mutex<Option<std::process::ChildStdin>>> = Arc::default();
            loop {
                let (s, job) = call(&base, &token, "POST", "/v1/macs/next", hello.clone()).await;
                if s == 204 {
                    continue;
                }
                assert_eq!(s, 200, "{job}");
                let path = format!("/v1/macs/jobs/{}", job["id"].as_str().unwrap());
                match job["type"].as_str().unwrap() {
                    "check" => {
                        call(&base, &token, "POST", &path, json!({"state": "here"})).await;
                    }
                    "stop" => drop(running.lock().unwrap().take()),
                    "forget" => {
                        let chats = app.home.join("record/chats");
                        std::fs::create_dir_all(&chats).unwrap();
                        let file = format!("{}.json", job["chat"].as_str().unwrap());
                        std::fs::write(chats.join(file), json!({"off": job["at"]}).to_string())
                            .unwrap();
                    }
                    "run" => {
                        call(&base, &token, "POST", &path, json!({"state": "started"})).await;
                        let mut order = json!({"ask": job["ask"], "mac": app.runner, "proofs": job["proofs"],
                            "linked": app.linked, "log": app.home.join("record/ran.jsonl"), "login_key": app.login_key,
                            "chat": job["chat"], "chat_ok": job["chat_ok"]});
                        if job["chat_proofs"].is_object() {
                            order["chat_proofs"] = job["chat_proofs"].clone();
                        }
                        let here = app.allowed_here.lock().unwrap().clone();
                        if !here.is_null() {
                            order["allowed_here"] = here;
                        }
                        let mut child = std::process::Command::new(BIN)
                            .arg("run-on-this-mac")
                            .env("HOME", &app.home)
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .spawn()
                            .unwrap();
                        let mut stdin = child.stdin.take().unwrap();
                        writeln!(stdin, "{order}").unwrap();
                        *running.lock().unwrap() = Some(stdin);
                        let (base, token) = (base.clone(), token.clone());
                        tokio::spawn(async move {
                            let out = tokio::task::spawn_blocking(move || child.wait_with_output())
                                .await
                                .unwrap()
                                .unwrap();
                            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
                            call(&base, &token, "POST", &path, v).await;
                        });
                    }
                    other => panic!("{other}"),
                }
            }
        })
    }
}

async fn ask(d: &Daemon, token: &str, text: &str, client: Option<&str>) -> (String, String) {
    let (_, conv) = d.call(token, "POST", "/v1/conversations", json!({})).await;
    let conv = conv["id"].as_str().unwrap().to_string();
    let run = ask_in(d, token, &conv, text, client).await;
    (conv, run)
}

async fn ask_in(d: &Daemon, token: &str, conv: &str, text: &str, client: Option<&str>) -> String {
    let mut body = json!({ "content": text });
    if let Some(c) = client {
        body["client"] = json!(c);
    }
    let path = format!("/v1/conversations/{conv}/messages");
    let (s, v) = d.call(token, "POST", &path, body).await;
    assert_eq!(s, 202, "{v}");
    v["run"].as_str().unwrap().to_string()
}

/// The reply to the latest of `n` requests, and that no card came up meanwhile.
async fn nth_reply(d: &Daemon, token: &str, conv: &str, n: usize) -> String {
    let path = format!("/v1/conversations/{conv}/messages");
    for _ in 0..800 {
        let (_, v) = d.call(token, "GET", "/v1/approvals", Value::Null).await;
        assert_eq!(v["approvals"], json!([]), "a card came up");
        let (_, v) = d.call(token, "GET", &path, Value::Null).await;
        let said: Vec<&str> = v["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| m["content"].as_str())
            .filter(|c| c.starts_with("SAW") || c.starts_with("PLAIN"))
            .collect();
        if said.len() >= n {
            return said[n - 1].to_string();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no reply {n} in {conv}");
}

async fn card(d: &Daemon, token: &str) -> Value {
    for _ in 0..400 {
        let (_, v) = d.call(token, "GET", "/v1/approvals", Value::Null).await;
        if let Some(a) = v["approvals"].as_array().and_then(|a| a.first()) {
            return a.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no card came up");
}

async fn reply(d: &Daemon, token: &str, conv: &str) -> String {
    for _ in 0..800 {
        let (_, v) = d
            .call(
                token,
                "GET",
                &format!("/v1/conversations/{conv}/messages"),
                Value::Null,
            )
            .await;
        let said = v["messages"].as_array().into_iter().flatten().find(|m| {
            m["role"] == "assistant"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("SAW") || c.starts_with("PLAIN"))
        });
        if let Some(m) = said {
            return m["content"].as_str().unwrap().to_string();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no reply in {conv}");
}

fn allowance(card: &Value) -> Allowance {
    let a = &card["args"];
    Allowance {
        id: a["id"].as_str().unwrap().into(),
        mac: a["mac"]["id"].as_str().unwrap().into(),
        command: a["command"].as_str().unwrap().into(),
        folder: a["folder"].as_str().unwrap().into(),
        expires: a["expires"].as_u64().unwrap(),
    }
}

const RUN: &str = r#"RUN {"command": "echo made > here.txt; pwd", "why": "Makes a small file."}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_allows_a_command_and_it_runs_once_in_their_own_login() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let mut app = App::new("runner-todd", &dir.path().join("home"));
    app.login_key = Some(d.paths.socket_dir().join("mac-login.key"));

    // Kip closed on the Mac: no card, and the model hears why.
    let (conv, _) = ask(&d, &d.mac, RUN, Some("kip")).await;
    let r = reply(&d, &d.mac, &conv).await;
    assert!(
        r.contains("Nothing ran") && r.contains("open Kip on their Mac"),
        "{r}"
    );

    let _open = app.open(&d, &d.mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, m) = d.call(&d.mac, "GET", "/v1/macs", Value::Null).await;
    assert_eq!(m["state"], "running", "{m}");
    assert_eq!(m["macs"][0]["name"], "Studio");

    // The card has everything, and nothing runs before the answer.
    let (conv, _) = ask(&d, &d.mac, RUN, Some("kip")).await;
    let c = card(&d, &d.mac).await;
    assert_eq!(c["tool"], "mac.run");
    assert_eq!(c["args"]["command"], "echo made > here.txt; pwd");
    assert_eq!(c["args"]["folder"], "~");
    assert_eq!(c["args"]["why"], "Makes a small file.");
    assert_eq!(c["args"]["mac"]["name"], "Studio");
    assert_eq!(c["args"]["mac"]["same_login"], true);
    assert!(c["args"].get("read").is_none());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!app.home.join("here.txt").exists());

    // From a paired iPhone of the owner's: this login's own agent vouches for it.
    let id = c["id"].as_str().unwrap();
    let phone = Devices::new(&d.paths).add("iPhone", false).unwrap().token;
    let (s, _) = d
        .call(
            &phone,
            "POST",
            &format!("/v1/approvals/{id}/approve"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200);
    let r = reply(&d, &d.mac, &conv).await;
    assert!(r.contains("It ran on Studio and finished"), "{r}");
    assert!(r.contains(&*app.home.to_string_lossy()), "{r}");
    assert!(app.home.join("here.txt").exists());

    // No: nothing runs.
    std::fs::remove_file(app.home.join("here.txt")).unwrap();
    let (conv, _) = ask(&d, &d.mac, RUN, Some("kip")).await;
    let id = card(&d, &d.mac).await["id"].as_str().unwrap().to_string();
    d.call(
        &d.mac,
        "POST",
        &format!("/v1/approvals/{id}/deny"),
        json!({}),
    )
    .await;
    let r = reply(&d, &d.mac, &conv).await;
    assert!(r.contains("did not allow"), "{r}");
    assert!(!app.home.join("here.txt").exists());

    // Never a card for an administrator command or one with a hidden character.
    for bad in ["sudo ls", "echo a\\u202eb"] {
        let text = format!(r#"RUN {{"command": "{bad}", "why": "x"}}"#);
        let (conv, _) = ask(&d, &d.mac, &text, Some("kip")).await;
        let r = reply(&d, &d.mac, &conv).await;
        assert!(r.contains("can't be asked for"), "{r}");
    }
    // Not in planloop's own CLI, which isn't a conversation in the app.
    let (conv, _) = ask(&d, &d.mac, "hello", None).await;
    assert!(reply(&d, &d.mac, &conv).await.contains("has_tool=false"));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_ends_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let mut app = App::new("runner-todd", &dir.path().join("home"));
    app.login_key = Some(d.paths.socket_dir().join("mac-login.key"));
    let _open = app.open(&d, &d.mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, run) = ask(
        &d,
        &d.mac,
        r#"RUN {"command": "touch began; sleep 6; touch finished", "why": "Waits."}"#,
        Some("kip"),
    )
    .await;
    let id = card(&d, &d.mac).await["id"].as_str().unwrap().to_string();
    d.call(
        &d.mac,
        "POST",
        &format!("/v1/approvals/{id}/approve"),
        json!({}),
    )
    .await;
    for _ in 0..200 {
        if app.home.join("began").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    d.call(&d.mac, "POST", &format!("/v1/runs/{run}/cancel"), json!({}))
        .await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(app.home.join("began").exists());
    assert!(!app.home.join("finished").exists());
    let log = std::fs::read_to_string(app.home.join("record/ran.jsonl")).unwrap();
    assert!(log.contains("\"stopped\""), "{log}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_family_members_commands_run_only_in_their_own_login_on_their_own_word() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let (phone, sams_mac) = d.add_sam().await;
    let todd = App {
        login_key: Some(d.paths.socket_dir().join("mac-login.key")),
        ..App::new("runner-todd", &dir.path().join("todd"))
    };
    let _todd = todd.open(&d, &d.mac);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Sam has only an iPhone in use: the owner's open Mac is not theirs.
    let (conv, _) = ask(&d, &phone, RUN, Some("kip")).await;
    let r = reply(&d, &phone, &conv).await;
    assert!(r.contains("only on their iPhone"), "{r}");

    // Sam's Kip opened in the owner's login doesn't count either.
    let wrong = App {
        login_key: todd.login_key.clone(),
        ..App::new("runner-sam-0", &dir.path().join("todd"))
    };
    let t = wrong.open(&d, &sams_mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (conv, _) = ask(&d, &phone, RUN, Some("kip")).await;
    let r = reply(&d, &phone, &conv).await;
    assert!(r.contains("their own login"), "{r}");
    t.abort();
    let _ = t.await;

    // In their own login. The iPhone was never linked to that Mac, so its OK isn't enough: the
    // agent in the owner's login passes it on, and Sam's Mac doesn't take its word.
    let key = "5a".repeat(32);
    let mut sam = App::new("runner-sam-1", &dir.path().join("sam"));
    let t = sam.open(&d, &sams_mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, m) = d.call(&phone, "GET", "/v1/macs", Value::Null).await;
    assert_eq!(m["macs"].as_array().unwrap().len(), 1, "{m}");
    let (conv, _) = ask(&d, &phone, RUN, Some("kip")).await;
    let c = card(&d, &phone).await;
    assert_eq!(c["args"]["mac"]["same_login"], false);
    // The owner sees no card of Sam's and can't answer it.
    let (_, v) = d.call(&d.mac, "GET", "/v1/approvals", Value::Null).await;
    assert_eq!(v["approvals"], json!([]));
    let path = format!("/v1/approvals/{}/approve", c["id"].as_str().unwrap());
    assert_eq!(d.call(&d.mac, "POST", &path, json!({})).await.0, 404);
    d.call(&phone, "POST", &path, json!({})).await;
    let r = reply(&d, &phone, &conv).await;
    assert!(r.contains("couldn't confirm"), "{r}");
    assert!(!sam.home.join("here.txt").exists() && !todd.home.join("here.txt").exists());

    // Linked once by a code on that Mac's screen: now it is.
    t.abort();
    let _ = t.await;
    sam.linked = json!([{"name": "Sam's iPhone", "key": key}]);
    let t = sam.open(&d, &sams_mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (conv, _) = ask(&d, &phone, RUN, Some("kip")).await;
    let c = card(&d, &phone).await;
    let path = format!("/v1/approvals/{}/approve", c["id"].as_str().unwrap());
    let proof = allowance(&c).proof(&key);
    d.call(&phone, "POST", &path, json!({ "proof": proof }))
        .await;
    let r = reply(&d, &phone, &conv).await;
    assert!(r.contains("It ran on Studio"), "{r}");
    assert!(sam.home.join("here.txt").exists());
    assert!(!todd.home.join("here.txt").exists());

    // Or allowed on that Mac itself.
    std::fs::remove_file(sam.home.join("here.txt")).unwrap();
    let (conv, _) = ask(&d, &sams_mac, RUN, Some("kip")).await;
    let c = card(&d, &sams_mac).await;
    *sam.allowed_here.lock().unwrap() = json!(allowance(&c));
    let path = format!("/v1/approvals/{}/approve", c["id"].as_str().unwrap());
    d.call(&sams_mac, "POST", &path, json!({})).await;
    let r = reply(&d, &sams_mac, &conv).await;
    assert!(r.contains("It ran on Studio"), "{r}");
    assert!(sam.home.join("here.txt").exists());

    // Closed again: said so, and which Mac.
    t.abort();
    let _ = t.await;
    let (conv, _) = ask(&d, &phone, RUN, Some("kip")).await;
    let r = reply(&d, &phone, &conv).await;
    assert!(r.contains("isn't open right now on Studio"), "{r}");
    d.stop().await;
}

fn run_in(folder: &str, command: &str) -> String {
    format!(
        "RUN {}",
        json!({"command": command, "why": "Part of the job.", "folder": folder})
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_answer_covers_a_chats_ordinary_commands() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let mut app = App::new("runner-todd", &dir.path().join("home"));
    std::fs::create_dir_all(app.home.join("Code/site")).unwrap();
    app.login_key = Some(d.paths.socket_dir().join("mac-login.key"));
    app.asks = Some("every");
    let _open = app.open(&d, &d.mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let site = "~/Code/site";

    // The first card offers it; a risky command's says what's risky and doesn't.
    let (risky, _) = ask(&d, &d.mac, &run_in(site, "git push"), Some("kip")).await;
    let c = card(&d, &d.mac).await;
    assert_eq!(c["args"]["risk"], "publishes");
    assert!(c["args"].get("whole_chat").is_none());
    assert!(c["timeout_secs"].as_u64().unwrap() > 11 * 3600, "{c}");
    let path =
        |c: &Value, what: &str| format!("/v1/approvals/{}/{what}", c["id"].as_str().unwrap());
    // Allow All in This Chat on it does nothing but deny what follows: it was never offered.
    d.call(&d.mac, "POST", &path(&c, "deny"), json!({"chat": {}}))
        .await;
    reply(&d, &d.mac, &risky).await;

    let (conv, _) = ask(&d, &d.mac, &run_in(site, "echo one > a.txt"), Some("kip")).await;
    let c = card(&d, &d.mac).await;
    assert_eq!(c["args"]["whole_chat"], true);
    assert!(c["args"].get("risk").is_none());
    let (s, _) = d
        .call(&d.mac, "POST", &path(&c, "approve"), json!({"chat": {}}))
        .await;
    assert_eq!(s, 200);
    assert!(nth_reply(&d, &d.mac, &conv, 1).await.contains("finished"));
    let commands = format!("/v1/conversations/{conv}/commands");
    let (_, v) = d.call(&d.mac, "GET", &commands, Value::Null).await;
    assert_eq!(v["allowed"], true);
    let history = format!("/v1/conversations/{conv}/messages");
    let (_, v) = d.call(&d.mac, "GET", &history, Value::Null).await;
    assert_eq!(v["commands_allowed"], true);

    // The next one runs with no card, and is recorded as allowed by that answer.
    ask_in(&d, &d.mac, &conv, &run_in(site, "cat a.txt"), Some("kip")).await;
    let r = nth_reply(&d, &d.mac, &conv, 2).await;
    assert!(r.contains("one"), "{r}");
    let log = std::fs::read_to_string(app.home.join("record/ran.jsonl")).unwrap();
    assert!(log.contains("\"allowed_on\":\"this chat\""), "{log}");

    // Another chat asks, and so does a risky one here.
    let (other, _) = ask(&d, &d.mac, &run_in(site, "cat a.txt"), Some("kip")).await;
    let c = card(&d, &d.mac).await;
    d.call(&d.mac, "POST", &path(&c, "deny"), json!({})).await;
    reply(&d, &d.mac, &other).await;
    ask_in(&d, &d.mac, &conv, &run_in(site, "rm a.txt"), Some("kip")).await;
    let c = card(&d, &d.mac).await;
    assert_eq!(c["args"]["risk"], "deletes");
    d.call(&d.mac, "POST", &path(&c, "deny"), json!({})).await;
    nth_reply(&d, &d.mac, &conv, 3).await;
    assert!(app.home.join("Code/site/a.txt").exists());

    // Taken back: the Mac forgets it too, so an old answer can't be used again.
    let (_, v) = d.call(&d.mac, "DELETE", &commands, Value::Null).await;
    assert_eq!(v["allowed"], false);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let kept = app.home.join(format!("record/chats/{conv}.json"));
    assert!(std::fs::read_to_string(kept).unwrap().contains("off"));
    ask_in(&d, &d.mac, &conv, &run_in(site, "cat a.txt"), Some("kip")).await;
    let c = card(&d, &d.mac).await;
    d.call(&d.mac, "POST", &path(&c, "deny"), json!({})).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typing_always_allow_counts_at_once_and_is_not_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let mut app = App::new("runner-todd", &dir.path().join("home"));
    std::fs::create_dir_all(app.home.join("Code/site")).unwrap();
    app.login_key = Some(d.paths.socket_dir().join("mac-login.key"));
    app.asks = Some("every");
    let _open = app.open(&d, &d.mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (conv, run) = ask(
        &d,
        &d.mac,
        &run_in("~/Code/site", "echo typed"),
        Some("kip"),
    )
    .await;
    card(&d, &d.mac).await;
    let (s, v) = d
        .call(
            &d.mac,
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            json!({"content": "Can you always allow these?", "client": "kip"}),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    assert_eq!(v["disposition"], "allowed");
    assert_eq!(v["allowed"], json!(["commands"]));
    assert_eq!(v["run"], run.as_str(), "no request of its own");
    let r = nth_reply(&d, &d.mac, &conv, 1).await;
    assert!(r.contains("typed"), "{r}");
    ask_in(
        &d,
        &d.mac,
        &conv,
        &run_in("~/Code/site", "echo again"),
        Some("kip"),
    )
    .await;
    assert!(nth_reply(&d, &d.mac, &conv, 2).await.contains("again"));

    // With a risky command's card up, it doesn't answer that one.
    ask_in(
        &d,
        &d.mac,
        &conv,
        &run_in("~/Code/site", "git push"),
        Some("kip"),
    )
    .await;
    let c = card(&d, &d.mac).await;
    d.call(
        &d.mac,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        json!({"content": "always allow", "client": "kip"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(card(&d, &d.mac).await["id"], c["id"]);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_family_members_whole_chat_needs_their_own_devices_proof() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let (phone, sams_mac) = d.add_sam().await;
    let key = "5a".repeat(32);
    let mut sam = App::new("runner-sam-1", &dir.path().join("sam"));
    std::fs::create_dir_all(sam.home.join("Code/x")).unwrap();
    sam.asks = Some("every");
    sam.linked = json!([{"name": "Sam's iPhone", "key": key}]);
    let _t = sam.open(&d, &sams_mac);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let approve = |c: &Value| format!("/v1/approvals/{}/approve", c["id"].as_str().unwrap());

    // The owner's agent passes on "the whole chat" without a proof: this command ran on its own
    // proof, and the next one asks again.
    let (conv, _) = ask(&d, &phone, &run_in("~/Code/x", "echo one"), Some("kip")).await;
    let c = card(&d, &phone).await;
    let proof = allowance(&c).proof(&key);
    d.call(
        &phone,
        "POST",
        &approve(&c),
        json!({"proof": proof, "chat": {}}),
    )
    .await;
    assert!(nth_reply(&d, &phone, &conv, 1).await.contains("one"));
    ask_in(
        &d,
        &phone,
        &conv,
        &run_in("~/Code/x", "echo two"),
        Some("kip"),
    )
    .await;
    let c = card(&d, &phone).await;

    // With the iPhone's proof for the chat, it holds.
    let ok = ChatOk::new(&conv, "runner-sam-1");
    d.call(
        &phone,
        "POST",
        &approve(&c),
        json!({"proof": allowance(&c).proof(&key),
               "chat": {"at": ok.at, "until": ok.until, "proof": ok.proof(&key)}}),
    )
    .await;
    assert!(nth_reply(&d, &phone, &conv, 2).await.contains("two"));
    ask_in(
        &d,
        &phone,
        &conv,
        &run_in("~/Code/x", "echo three"),
        Some("kip"),
    )
    .await;
    assert!(nth_reply(&d, &phone, &conv, 3).await.contains("three"));
    d.stop().await;
}
