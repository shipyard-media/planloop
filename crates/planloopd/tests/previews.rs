//! Seeing what the agent made: project files for paired devices, `user.show` cards with a
//! check by "Kip on the Mac" (an admin device that polls for pages to open), and share links.
//! A scripted OpenAI-compatible model on 127.0.0.1 answers.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloop_contract::validate_trace_replay;
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
struct Script {
    turns: Arc<Mutex<VecDeque<Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn data(v: Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {v}\n\n")))
}

/// Each turn is `{"text": …}` or `{"call": name, "args": {...}}`.
async fn completions(State(s): State<Script>, body: Bytes) -> Response {
    s.requests
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap());
    let turn = s
        .turns
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(json!({"text": "Done."}));
    let mut chunks = Vec::new();
    let finish = if let Some(name) = turn["call"].as_str() {
        chunks.push(data(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":name,"arguments":turn["args"].to_string()}}]}}]})));
        "tool_calls"
    } else {
        chunks.push(data(
            json!({"choices":[{"index":0,"delta":{"content":turn["text"]}}]}),
        ));
        "stop"
    };
    chunks.push(data(
        json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
    ));
    chunks.push(data(
        json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":5}}),
    ));
    chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

struct Daemon {
    base: String,
    mac: String,
    phone: String,
    paths: Paths,
    project: std::path::PathBuf,
    script: Script,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        no_real_exeat();
        let script = Script::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(script.clone());
        let ml = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = format!("http://127.0.0.1:{}/v1", ml.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(ml, app).await.unwrap() });

        let project = root.join("project");
        std::fs::create_dir_all(project.join("demo")).unwrap();
        std::fs::write(
            project.join("demo/index.html"),
            "<title>Dog</title><script src=\"app.js\"></script>",
        )
        .unwrap();
        std::fs::write(project.join("demo/app.js"), "console.log('woof')").unwrap();
        std::fs::write(
            project.join("demo/notes.txt"),
            format!("key: sk-ant-{}", "a".repeat(40)),
        )
        .unwrap();
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::write(project.join(".git/config"), "secret").unwrap();
        std::fs::write(project.join("big.mp4"), vec![7u8; 1000]).unwrap();
        let project = project.canonicalize().unwrap();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: {{ base_url: \"{model}\", model: \"mock\" }}\nexeat:\n  tools: {{ project: \"{}\", command: /nonexistent/exeat }}\nconversations:\n  auto_title: false\n",
                project.display()
            ),
        )
        .unwrap();
        let paths = Paths::under(root);
        let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
        let devices = Devices::new(&paths);
        let mac = devices.add("This Mac", true).unwrap().token;
        let phone = devices.add("iPhone", false).unwrap().token;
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
                // No Tailscale CLI: pairing links aren't what these tests are about.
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
            mac,
            phone,
            paths,
            project,
            script,
            stop: Some(tx),
            handle,
        }
    }

    fn req(&self, token: &str, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
    }

    fn plain(&self, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new().get(format!("{}{path}", self.base))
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
async fn project_files_reach_paired_devices_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    let r = d
        .req(&d.phone, Method::GET, "/v1/files/demo/index.html")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    assert!(r.text().await.unwrap().contains("<title>Dog</title>"));

    // A folder is its index.html; a script beside it loads too.
    let r = d
        .req(&d.phone, Method::GET, "/v1/files/demo/")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = d
        .req(&d.phone, Method::GET, "/v1/files/demo/app.js")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.headers()["content-type"],
        "text/javascript; charset=utf-8"
    );

    // A range, the way video players ask.
    let r = d
        .req(&d.phone, Method::GET, "/v1/files/big.mp4")
        .header("range", "bytes=10-19")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 206);
    assert_eq!(r.headers()["content-range"], "bytes 10-19/1000");
    assert_eq!(r.bytes().await.unwrap().len(), 10);

    for (path, code) in [
        ("/v1/files/.git/config", 403),
        // (The client folds `%2E%2E` into `..` and the path out of /v1/files/.)
        ("/v1/files/demo/%2E%2E/%2E%2E/config.yaml", 404),
        ("/v1/files/nothing.html", 404),
    ] {
        let r = d.req(&d.phone, Method::GET, path).send().await.unwrap();
        assert_eq!(r.status(), code, "{path}");
    }

    // Without a token, nothing.
    let r = d.plain("/v1/files/demo/index.html").send().await.unwrap();
    assert_eq!(r.status(), 401);
    // Only the Mac checks pages.
    let r = d
        .req(&d.phone, Method::GET, "/v1/renders/next")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn share_links_open_one_folder_without_a_token_until_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    let made: Value = d
        .req(&d.phone, Method::POST, "/v1/shares")
        .json(&json!({"path": "demo/index.html"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let link = made["path"].as_str().unwrap().to_string();
    assert!(
        link.starts_with("/s/") && link.ends_with("/index.html"),
        "{made}"
    );
    let folder = link.trim_end_matches("index.html").to_string();

    let r = d.plain(&link).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .starts_with("sandbox allow-scripts"));
    let r = d.plain(&format!("{folder}app.js")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // Text that holds a key isn't shared, and nothing outside the folder is.
    let r = d.plain(&format!("{folder}notes.txt")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = d
        .plain(&format!("{folder}../big.mp4"))
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 200);
    let r = d
        .plain(&format!("{folder}%2E%2E/big.mp4"))
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 200);
    // The project folder itself through a device: notes.txt is the person's own, so it opens.
    let r = d
        .req(&d.phone, Method::GET, "/v1/files/demo/notes.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let list: Value = d
        .req(&d.phone, Method::GET, "/v1/shares")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["shares"][0]["file"], "demo/index.html");
    let id = made["id"].as_str().unwrap();
    let r = d
        .req(&d.phone, Method::DELETE, &format!("/v1/shares/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = d.plain(&link).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(r.text().await.unwrap().contains("expired or was stopped"));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_shows_a_page_the_mac_checked_and_history_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    {
        let mut t = d.script.turns.lock().unwrap();
        t.push_back(json!({"call": "preview__check", "args": {"path": "/work/demo/index.html"}}));
        t.push_back(
            json!({"call": "user__show", "args": {"path": "demo", "title": "Dog by the pond"}}),
        );
        t.push_back(json!({"text": "It's ready to open."}));
    }

    // Kip on the Mac: answer every page it's handed.
    let mac = {
        let (base, token) = (d.base.clone(), d.mac.clone());
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let mut done = 0;
            while done < 2 {
                let r = client
                    .get(format!("{base}/v1/renders/next"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                if r.status() == 204 {
                    continue;
                }
                let job: Value = r.json().await.unwrap();
                let id = job["id"].as_str().unwrap();
                // It loads the page the way the viewer does.
                let page = client
                    .get(format!("{base}/v1/files/{}", job["path"].as_str().unwrap()))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(page.status(), 200);
                let r = client
                    .post(format!("{base}/v1/renders/{id}/image"))
                    .bearer_auth(&token)
                    .body(b"\x89PNG\r\n\x1a\npicture".to_vec())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
                let r = client
                    .post(format!("{base}/v1/renders/{id}"))
                    .bearer_auth(&token)
                    .json(&json!({"loaded": true, "title": "Dog", "errors": ["Uncaught TypeError: dog.walk is not a function"]}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
                done += 1;
            }
        })
    };
    // Let the Mac's first poll arrive, so the agent knows a checker is there.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let conv: Value = d
        .req(&d.phone, Method::POST, "/v1/conversations")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv = conv["id"].as_str().unwrap().to_string();
    let posted = d
        .req(
            &d.phone,
            Method::POST,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .json(&json!({"content": "Make a dog demo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(posted.status(), 202);
    let run = posted.json::<Value>().await.unwrap()["run"]
        .as_str()
        .unwrap()
        .to_string();
    let mut state = Value::Null;
    for _ in 0..400 {
        state = d
            .req(&d.phone, Method::GET, &format!("/v1/runs/{run}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if state["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state["state"], "success", "{state}");
    tokio::time::timeout(Duration::from_secs(5), mac)
        .await
        .unwrap()
        .unwrap();

    // The model heard what the Mac saw, both times.
    let reqs = d.script.requests.lock().unwrap().clone();
    // It was told how the user sees its work, in plain words, so it never sends them to a
    // hosting site.
    let system = reqs[0]["messages"][0]["content"].as_str().unwrap();
    assert_eq!(reqs[0]["messages"][0]["role"], "system");
    assert!(
        system.contains("show it to them with user__show"),
        "{system}"
    );
    assert!(system.contains("never ask them to publish it"), "{system}");
    assert!(system.contains("preview__check"), "{system}");
    let tool_text = |i: usize| {
        reqs[i]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        tool_text(1).contains("dog.walk is not a function"),
        "{}",
        tool_text(1)
    );
    assert!(
        tool_text(2).starts_with("Shown to the user"),
        "{}",
        tool_text(2)
    );

    let history: Value = d
        .req(
            &d.phone,
            Method::GET,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let previews = history["previews"].as_array().expect("previews");
    assert_eq!(previews.len(), 1, "{history}");
    let p = &previews[0];
    assert_eq!(p["path"], "demo/index.html");
    assert_eq!(p["title"], "Dog by the pond");
    assert_eq!(p["kind"], "page");
    assert_eq!(p["run"], run.as_str());
    assert_eq!(p["loaded"], true);
    assert_eq!(p["image"], true);
    let id = p["id"].as_str().unwrap();
    let pic = d
        .req(&d.phone, Method::GET, &format!("/v1/previews/{id}/image"))
        .send()
        .await
        .unwrap();
    assert_eq!(pic.status(), 200);
    assert_eq!(pic.headers()["content-type"], "image/png");

    let trace = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    assert!(
        validate_trace_replay(&trace).is_empty(),
        "{:?}",
        validate_trace_replay(&trace)
    );
    assert!(
        !d.project.join(".kip").exists(),
        "nothing is written to the project"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_mac_a_page_is_shown_unchecked_and_the_agent_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    {
        let mut t = d.script.turns.lock().unwrap();
        t.push_back(json!({"call": "user__show", "args": {"path": "demo/index.html"}}));
        t.push_back(json!({"call": "user__show", "args": {"path": "../outside.html"}}));
        t.push_back(json!({"text": "Ready."}));
    }
    let conv: Value = d
        .req(&d.phone, Method::POST, "/v1/conversations")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv = conv["id"].as_str().unwrap().to_string();
    let run = d
        .req(
            &d.phone,
            Method::POST,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .json(&json!({"content": "Show me"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["run"]
        .as_str()
        .unwrap()
        .to_string();
    for _ in 0..400 {
        let s: Value = d
            .req(&d.phone, Method::GET, &format!("/v1/runs/{run}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if s["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reqs = d.script.requests.lock().unwrap().clone();
    let last_tool = |i: usize| {
        reqs[i]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(last_tool(1).contains("wasn't checked"), "{}", last_tool(1));
    assert!(last_tool(2).starts_with("Error:"), "{}", last_tool(2));
    let history: Value = d
        .req(
            &d.phone,
            Method::GET,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let previews = history["previews"].as_array().unwrap();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0]["title"], "index.html");
    assert!(previews[0].get("checked").is_none());
    d.stop().await;
}

// Mock of exeat running the unmodified `agy` CLI inside a container (#101): when
// `PLANLOOP_AGY_BIN` names an executable, the mock runs it in `body.project` with
// `body.command` plus `--model=<body.model>`, feeding `body.prompt` on stdin, and records
// the request so tests can assert the container contract.
use tokio::io::AsyncWriteExt as _;

fn mock_container_agy_bin() -> Option<std::path::PathBuf> {
    let raw = std::env::var_os("PLANLOOP_AGY_BIN")?;
    let p = std::path::PathBuf::from(raw);
    (p.is_absolute() && p.is_file()).then_some(p)
}

async fn run_mock_container_agy(bin: &Path, body: &Value) -> (String, i32) {
    let mut cmd = tokio::process::Command::new(bin);
    if let Some(args) = body["command"].as_array() {
        for a in args.iter().filter_map(|a| a.as_str()) {
            cmd.arg(a);
        }
    }
    if let Some(m) = body["model"].as_str().filter(|m| !m.is_empty()) {
        cmd.arg(format!("--model={m}"));
    }
    if let Some(p) = body["project"].as_str() {
        cmd.current_dir(p);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (format!("mock container agy failed to start: {e}"), 127i32),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin
            .write_all(body["prompt"].as_str().unwrap_or("").as_bytes())
            .await;
    }
    match child.wait_with_output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.status.success() {
                text.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            (text, out.status.code().unwrap_or(1))
        }
        Err(e) => (format!("mock container agy failed: {e}"), 127i32),
    }
}

#[derive(Clone, Default)]
struct PreviewMockExeat {
    list: Arc<Mutex<Vec<Value>>>,
}

async fn start_preview_mock_exeat(sock: &Path) -> oneshot::Sender<()> {
    use axum::routing::get;
    let _ = std::fs::remove_file(sock);
    let st = PreviewMockExeat::default();
    let app = Router::new()
        .route("/v1/health", get(|| async { axum::Json(json!({"ok": true, "capabilities": ["mcp_bridge"]})) }))
        .route("/v1/setup", get(|| async {
            axum::Json(json!({"ready": true, "mcp_bridge": true, "agents": [
                {"name": "agy", "available": false, "auth": "none", "subscription_signed_in": true}
            ]}))
        }))
        .route("/v1/addons", get(|| async { axum::Json(json!({"agents": []})) }))
        .route("/v1/events", get(|| async {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream::pending::<Result<Bytes, Infallible>>()))
                .unwrap()
        }))
        .route("/v1/sessions", get(|State(st): State<PreviewMockExeat>| async move {
            let rows = st.list.lock().unwrap().clone();
            axum::Json(json!({"sessions": rows}))
        }).post(|State(st): State<PreviewMockExeat>, axum::Json(body): axum::Json<Value>| async move {
            let sbx = {
                let mut l = st.list.lock().unwrap();
                let id = format!("sbx_pv{:04}", l.len() + 1);
                l.push(json!({"id": id, "status": "running", "exit_code": null, "last_line": ""}));
                id
            };
            let (text, code) = match mock_container_agy_bin() {
                Some(bin) => run_mock_container_agy(&bin, &body).await,
                None => (String::new(), 127),
            };
            let mut l = st.list.lock().unwrap();
            if let Some(r) = l.iter_mut().find(|r| r["id"] == sbx.as_str()) {
                r["status"] = json!("exited");
                r["exit_code"] = json!(code);
                r["last_line"] = json!(text);
                r["log"] = json!(text);
            }
            axum::Json(json!({"id": sbx, "status": "running"}))
        }))
        .route("/v1/sessions/{id}/log", get(|State(st): State<PreviewMockExeat>, axum::extract::Path(id): axum::extract::Path<String>| async move {
            let text = st.list.lock().unwrap().iter().find(|r| r["id"] == id.as_str()).and_then(|r| r["log"].as_str().map(str::to_string)).unwrap_or_default();
            ([("content-type", "text/plain")], text)
        }))
        .route("/v1/sessions/{id}/stop", post(|| async { axum::Json(json!({"ok": true})) }))
        .with_state(st);
    let listener = tokio::net::UnixListener::bind(sock).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    tx
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_preview_from_host_agy_turn_serves_html_and_rejects_escapes() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret_html = outside.path().join("secret.html");
    std::fs::write(&secret_html, "<title>Outside Secret</title>").unwrap();

    let mock_agy = dir.path().join("mock-agy");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  exit 0
fi
cat > bill-splitter.html <<'HTML'
<!doctype html>
<html>
<head><meta charset="utf-8"><title>Bill Splitter</title></head>
<body><h1>Split the Bill</h1><script>window.ok = true;</script></body>
</html>
HTML
ln -sf "{secret}" evil.html
mkdir -p .hidden
printf '<title>Hidden</title>' > .hidden/leak.html
printf 'Built your interactive bill splitter.\n'
"#,
        secret = secret_html.display(),
    );
    std::fs::write(&mock_agy, script).unwrap();
    std::fs::set_permissions(&mock_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    struct AgyEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
                None => std::env::remove_var("PLANLOOP_AGY_BIN"),
            }
        }
    }
    let _agy_guard = AgyEnvGuard(std::env::var_os("PLANLOOP_AGY_BIN"));
    std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);
    // #101: the subscription agy turn runs in an exeat container (mock exeat here).
    let exeat_sock = dir.path().join("mock-exeat.sock");
    let _exeat_stop = start_preview_mock_exeat(&exeat_sock).await;
    std::env::set_var("EXEAT_SOCKET", &exeat_sock);

    let d = Daemon::start(dir.path()).await;
    let _ = symlink(&secret_html, d.project.join("escape_link.html"));

    let conv: Value = d
        .req(&d.phone, Method::POST, "/v1/conversations")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv = conv["id"].as_str().unwrap().to_string();

    let set_model = d
        .req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{conv}/model"),
        )
        .json(&json!({"alias": "agent/agy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_model.status(), 200);

    let sse_resp = d
        .req(&d.phone, Method::GET, &format!("/v1/events?conv={conv}"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let sse_task = tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut stream = sse_resp.bytes_stream();
        let mut buf = String::new();
        let mut preview_events: Vec<Value> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
            let Some(Ok(bytes)) = chunk.ok().flatten() else {
                break;
            };
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf = buf[pos + 2..].to_string();
                for line in frame.lines() {
                    if let Some(payload) = line.strip_prefix("data: ") {
                        if let Ok(v) = serde_json::from_str::<Value>(payload) {
                            if v["type"] == "preview" {
                                preview_events.push(v);
                            } else if v["type"] == "run.end" {
                                return preview_events;
                            }
                        }
                    }
                }
            }
        }
        preview_events
    });

    let posted = d
        .req(
            &d.phone,
            Method::POST,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .json(&json!({"content": "Make a bill splitter HTML page"}))
        .send()
        .await
        .unwrap();
    assert_eq!(posted.status(), 202);
    let run = posted.json::<Value>().await.unwrap()["run"]
        .as_str()
        .unwrap()
        .to_string();

    let mut state = Value::Null;
    for _ in 0..400 {
        state = d
            .req(&d.phone, Method::GET, &format!("/v1/runs/{run}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if state["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state["state"], "success", "{state}");

    let sse_previews = tokio::time::timeout(Duration::from_secs(5), sse_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sse_previews.len(), 1, "sse previews: {sse_previews:?}");
    assert_eq!(sse_previews[0]["preview"]["path"], "bill-splitter.html");
    assert_eq!(sse_previews[0]["preview"]["title"], "Bill Splitter");
    assert_eq!(sse_previews[0]["preview"]["kind"], "page");

    let history: Value = d
        .req(
            &d.phone,
            Method::GET,
            &format!("/v1/conversations/{conv}/messages"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let previews = history["previews"].as_array().expect("previews array");
    assert_eq!(previews.len(), 1, "history previews: {previews:?}");
    assert_eq!(previews[0]["path"], "bill-splitter.html");
    assert_eq!(previews[0]["title"], "Bill Splitter");
    assert_eq!(previews[0]["kind"], "page");

    let fetched = d
        .req(&d.phone, Method::GET, "/v1/files/bill-splitter.html")
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(
        fetched.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert!(fetched.text().await.unwrap().contains("Split the Bill"));

    let unauth = d
        .plain("/v1/files/bill-splitter.html")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    for bad in [
        "/v1/files/evil.html",
        "/v1/files/escape_link.html",
        "/v1/files/.hidden/leak.html",
    ] {
        let r = d.req(&d.phone, Method::GET, bad).send().await.unwrap();
        assert_eq!(r.status(), 403, "{bad} should be refused");
    }

    let trace_raw = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "trace violations: {violations:?}");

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
