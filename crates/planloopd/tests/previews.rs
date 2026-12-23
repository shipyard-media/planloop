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

/// `PLANLOOP_AGY_BIN` is one per process: tests that point it at a mock agy take turns.
static AGY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
                // It loads the page the way the viewer does: from the conversation's folder.
                let url = job["url"].as_str().unwrap();
                assert!(
                    url.starts_with("/v1/conversations/conv_")
                        && url.ends_with("/files/demo/index.html"),
                    "{job}"
                );
                let page = client
                    .get(format!("{base}{url}"))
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

    // The dog demo is in the configured project: this conversation works there.
    let conv: Value = d
        .req(&d.phone, Method::POST, "/v1/conversations")
        .json(&json!({"project": d.project}))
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
    assert_eq!(
        p["url"],
        format!("/v1/conversations/{conv}/files/demo/index.html")
    );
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
        .json(&json!({"project": d.project}))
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
async fn host_agy_chat_turn_works_in_its_own_folder_and_foreign_writes_get_no_card() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let _agy = AGY_LOCK.lock().await;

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

    let conv: Value = d
        .req(&d.phone, Method::POST, "/v1/conversations")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(conv["workspace"], json!({"kind": "isolated"}), "{conv}");
    let conv = conv["id"].as_str().unwrap().to_string();
    let own = d.paths.conv_workspace(&conv);
    // A new conversation's folder is empty: no leftovers, not even a git repository.
    assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
    let _ = symlink(&secret_html, own.join("escape_link.html"));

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
        // An explicit chat turn: a single-file request on `auto` would take the writing
        // single-turn artifact fast path (tests/artifact_fast_path.rs) instead.
        .json(&json!({"content": "Make a bill splitter HTML page", "workflow": "chat"}))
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
    // A chat turn is read-only and used no write tool, so whatever changed in the folder isn't
    // its work: no card (#104).
    assert!(sse_previews.is_empty(), "sse previews: {sse_previews:?}");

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
    assert!(
        history["previews"].as_array().is_none_or(|p| p.is_empty()),
        "history previews: {history}"
    );

    // agy ran in the conversation's own folder, not the shared project.
    assert!(own.join("bill-splitter.html").is_file());
    assert!(!d.project.join("bill-splitter.html").exists());

    let page = format!("/v1/conversations/{conv}/files/bill-splitter.html");
    let fetched = d.req(&d.phone, Method::GET, &page).send().await.unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(
        fetched.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert!(fetched.text().await.unwrap().contains("Split the Bill"));
    // The shared folder's route doesn't reach it.
    let legacy = d
        .req(&d.phone, Method::GET, "/v1/files/bill-splitter.html")
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), 404);

    let unauth = d.plain(&page).send().await.unwrap();
    assert_eq!(unauth.status(), 401);

    for bad in ["evil.html", "escape_link.html", ".hidden/leak.html"] {
        let path = format!("/v1/conversations/{conv}/files/{bad}");
        let r = d.req(&d.phone, Method::GET, &path).send().await.unwrap();
        assert_eq!(r.status(), 403, "{bad} should be refused");
    }

    let trace_raw = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "trace violations: {violations:?}");

    d.stop().await;
}

impl Daemon {
    async fn new_conv(&self, body: Value) -> reqwest::Response {
        self.req(&self.phone, Method::POST, "/v1/conversations")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn status(&self, method: Method, path: &str) -> u16 {
        self.req(&self.phone, method, path)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn wait_run(&self, run: &str) -> Value {
        let mut state = Value::Null;
        for _ in 0..400 {
            state = self
                .req(&self.phone, Method::GET, &format!("/v1/runs/{run}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if state["state"] != "running" && state["state"] != "queued" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        state
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_conversation_sees_only_its_own_folder() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    let a: Value = d.new_conv(json!({})).await.json().await.unwrap();
    let b: Value = d.new_conv(json!({})).await.json().await.unwrap();
    assert_eq!(a["workspace"], json!({"kind": "isolated"}));
    let (a, b) = (
        a["id"].as_str().unwrap().to_string(),
        b["id"].as_str().unwrap().to_string(),
    );
    let (a_dir, b_dir) = (d.paths.conv_workspace(&a), d.paths.conv_workspace(&b));
    assert_ne!(a_dir, b_dir);
    // Beside sessions/, never inside it, so no trace or meta is ever among its files.
    assert!(!a_dir.starts_with(d.paths.sessions()));
    std::fs::write(a_dir.join("x.html"), "<title>A's page</title>").unwrap();

    // A's file through A's route; not through B's, and not through the shared folder's.
    let r = d
        .req(
            &d.phone,
            Method::GET,
            &format!("/v1/conversations/{a}/files/x.html"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("A's page"));
    assert_eq!(
        d.status(Method::GET, &format!("/v1/conversations/{b}/files/x.html"))
            .await,
        404
    );
    assert_eq!(d.status(Method::GET, "/v1/files/x.html").await, 404);
    // …nor the shared folder's leftovers through B, nor anything of planloopd's own.
    assert_eq!(
        d.status(
            Method::GET,
            &format!("/v1/conversations/{b}/files/demo/index.html")
        )
        .await,
        404
    );
    for bad in [
        format!("/v1/conversations/{b}/files/%2E%2E/{a}/x.html"),
        format!("/v1/conversations/{a}/files/%2E%2E/%2E%2E/sessions/{a}/meta.json"),
        "/v1/conversations/conv_NOPE1/files/x.html".to_string(),
        "/v1/conversations/nope/files/x.html".to_string(),
    ] {
        assert_ne!(d.status(Method::GET, &bad).await, 200, "{bad}");
    }
    let unauth = d
        .plain(&format!("/v1/conversations/{a}/files/x.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // A share link made for A opens A's folder; B has no such file to share.
    let made: Value = d
        .req(&d.phone, Method::POST, "/v1/shares")
        .json(&json!({"path": "x.html", "conv": a}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let link = made["path"].as_str().unwrap().to_string();
    let r = d.plain(&link).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("A's page"));
    let r = d
        .req(&d.phone, Method::POST, "/v1/shares")
        .json(&json!({"path": "x.html", "conv": b}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Deleting A removes its folder, and its link stops opening; B's folder stays.
    assert_eq!(
        d.status(Method::DELETE, &format!("/v1/conversations/{a}"))
            .await,
        200
    );
    assert!(!a_dir.exists());
    assert!(b_dir.is_dir());
    assert_ne!(d.plain(&link).send().await.unwrap().status(), 200);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_conversations_keep_the_shared_folder_and_projects_are_attached_on_purpose() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;

    // A conversation from before workspaces: meta.json without `workspace`.
    let old = "conv_01LEGACY0000000000000000";
    std::fs::create_dir_all(d.paths.conv_dir(old)).unwrap();
    std::fs::write(
        d.paths.conv_dir(old).join("meta.json"),
        r#"{"title": "Dog demo"}"#,
    )
    .unwrap();
    for path in [
        "/v1/files/demo/index.html".to_string(),
        format!("/v1/conversations/{old}/files/demo/index.html"),
    ] {
        assert_eq!(d.status(Method::GET, &path).await, 200, "{path}");
    }
    // Deleting it never touches the shared folder.
    assert_eq!(
        d.status(Method::DELETE, &format!("/v1/conversations/{old}"))
            .await,
        200
    );
    assert!(d.project.join("demo/index.html").is_file());

    // A configured project may be attached; anything else is refused.
    let r = d.new_conv(json!({"project": d.project})).await;
    assert_eq!(r.status(), 201);
    let p: Value = r.json().await.unwrap();
    assert_eq!(p["workspace"]["kind"], "project");
    assert_eq!(p["workspace"]["path"], d.project.display().to_string());
    let p = p["id"].as_str().unwrap().to_string();
    assert!(!d.paths.conv_workspace(&p).exists(), "no folder of its own");
    assert_eq!(
        d.status(
            Method::GET,
            &format!("/v1/conversations/{p}/files/demo/index.html")
        )
        .await,
        200
    );
    let elsewhere = tempfile::tempdir().unwrap();
    for bad in [
        json!({"project": elsewhere.path()}),
        json!({"project": "relative/folder"}),
        json!({"project": d.paths.home.join("sessions")}),
        json!({"project": 42}),
    ] {
        let r = d.new_conv(bad.clone()).await;
        assert_eq!(r.status(), 400, "{bad}");
    }

    // PUT …/workspace attaches and detaches.
    let c: Value = d.new_conv(json!({})).await.json().await.unwrap();
    let c = c["id"].as_str().unwrap().to_string();
    let put = |body: Value| {
        d.req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{c}/workspace"),
        )
        .json(&body)
    };
    let r = put(json!({"project": elsewhere.path()}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r: Value = put(json!({"project": d.project}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["workspace"]["kind"], "project", "{r}");
    assert_eq!(
        d.status(
            Method::GET,
            &format!("/v1/conversations/{c}/files/demo/index.html")
        )
        .await,
        200
    );
    let r: Value = put(json!({"project": null}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["workspace"], json!({"kind": "isolated"}), "{r}");
    assert_eq!(
        d.status(
            Method::GET,
            &format!("/v1/conversations/{c}/files/demo/index.html")
        )
        .await,
        404
    );
    let r = d
        .req(
            &d.phone,
            Method::PUT,
            "/v1/conversations/conv_NOPE1/workspace",
        )
        .json(&json!({"project": null}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Deleting an attached conversation never deletes the project.
    assert_eq!(
        d.status(Method::DELETE, &format!("/v1/conversations/{p}"))
            .await,
        200
    );
    assert!(d.project.join("demo/index.html").is_file());

    // A project that is no longer configured is refused, not swapped for another folder.
    std::fs::write(
        d.paths.config(),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: \"mock\" }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let r: Value = d.new_conv(json!({})).await.json().await.unwrap();
    let q = r["id"].as_str().unwrap().to_string();
    std::fs::write(
        d.paths.conv_dir(&q).join("meta.json"),
        format!(
            r#"{{"workspace": {{"kind": "project", "path": "{}"}}}}"#,
            d.project.display()
        ),
    )
    .unwrap();
    let r = d
        .req(
            &d.phone,
            Method::POST,
            &format!("/v1/conversations/{q}/messages"),
        )
        .json(&json!({"content": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert!(r.text().await.unwrap().contains("no longer configured"));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_greeting_in_a_new_conversation_sees_nothing_old_and_gets_no_card() {
    use std::os::unix::fs::PermissionsExt;
    let _agy = AGY_LOCK.lock().await;

    let dir = tempfile::tempdir().unwrap();
    let d0 = tempfile::tempdir().unwrap();
    // The shared folder holds an old project, as in #104…
    let shared = dir.path().join("project");
    std::fs::create_dir_all(shared.join("bill-splitter")).unwrap();
    std::fs::write(
        shared.join("bill-splitter/index.html"),
        "<title>Split the Bill</title>",
    )
    .unwrap();
    // …and while the greeting runs, something else writes another page there.
    let mock_agy = d0.path().join("mock-agy");
    std::fs::write(
        &mock_agy,
        format!(
            r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  exit 0
fi
printf '<title>Split the Bill v2</title>' > "{shared}/index.html"
printf 'Hi! entries=%s\n' "$(ls -A | wc -l | tr -d ' ')"
"#,
            shared = shared.canonicalize().unwrap().display()
        ),
    )
    .unwrap();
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
    // An old conversation still uses the shared folder.
    let old = "conv_01LEGACY0000000000000001";
    std::fs::create_dir_all(d.paths.conv_dir(old)).unwrap();

    let b: Value = d.new_conv(json!({})).await.json().await.unwrap();
    let b = b["id"].as_str().unwrap().to_string();
    let r = d
        .req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{b}/model"),
        )
        .json(&json!({"alias": "agent/agy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let posted: Value = d
        .req(
            &d.phone,
            Method::POST,
            &format!("/v1/conversations/{b}/messages"),
        )
        .json(&json!({"content": "hi, how's it?"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(posted["workflow"].is_null(), "{posted}");
    let state = d.wait_run(posted["run"].as_str().unwrap()).await;
    assert_eq!(state["state"], "success", "{state}");

    let trace = std::fs::read_to_string(d.paths.trace(&b)).unwrap();
    assert!(validate_trace_replay(&trace).is_empty());
    let events: Vec<Value> = trace
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        !events.iter().any(|e| e["type"] == "preview"),
        "a greeting gets no card: {trace}"
    );
    let reply = events
        .iter()
        .find(|e| e["type"] == "message" && e["role"] == "assistant")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    // agy ran in B's own folder, and it was empty: nothing to talk about but the greeting.
    assert!(reply.contains("entries=0"), "{reply}");
    assert!(!d.paths.conv_workspace(&b).join(".git").exists());
    let history: Value = d
        .req(
            &d.phone,
            Method::GET,
            &format!("/v1/conversations/{b}/messages"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        history["previews"].as_array().is_none_or(|p| p.is_empty()),
        "{history}"
    );
    // The old conversation's view of the shared folder is unchanged.
    assert_eq!(
        d.status(
            Method::GET,
            &format!("/v1/conversations/{old}/files/bill-splitter/index.html")
        )
        .await,
        200
    );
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

/// Bosun's review of #108: a conversation that started in its own folder and later attached a
/// project still loses its own folder when deleted; the project stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bosun_review_delete_after_attaching_a_project_removes_the_isolated_folder() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    let c: Value = d.new_conv(json!({})).await.json().await.unwrap();
    let c = c["id"].as_str().unwrap().to_string();
    let own = d.paths.conv_workspace(&c);
    std::fs::write(own.join("mine.txt"), "x").unwrap();
    let r = d
        .req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{c}/workspace"),
        )
        .json(&json!({"project": d.project}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(own.is_dir());
    assert_eq!(
        d.status(Method::DELETE, &format!("/v1/conversations/{c}"))
            .await,
        200
    );
    assert!(!own.exists(), "the isolated folder is gone");
    assert!(
        d.project.join("demo/index.html").is_file(),
        "the project stays"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_ticks_a_list_and_what_was_made_is_in_one_place() {
    let _agy = AGY_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::start(dir.path()).await;
    {
        let mut t = d.script.turns.lock().unwrap();
        t.push_back(json!({"text": "Here's your list:\n\n- [ ] Headlamp\n- [ ] Rain shell"}));
        t.push_back(json!({"text": "The rain shell."}));
        t.push_back(json!({"call": "user__show", "args": {"path": "demo/index.html"}}));
        t.push_back(json!({"text": "Ready."}));
        t.push_back(json!({"call": "user__show", "args": {"path": "demo/index.html"}}));
        t.push_back(json!({"text": "Changed."}));
        t.push_back(json!({"call": "user__show", "args": {"path": "big.mp4"}}));
        t.push_back(json!({"text": "And a film."}));
    }
    let get = |path: String| {
        let r = d.req(&d.phone, Method::GET, &path);
        async move { r.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let say = |conv: String, text: &'static str| {
        let d = &d;
        async move {
            let run = d
                .req(
                    &d.phone,
                    Method::POST,
                    &format!("/v1/conversations/{conv}/messages"),
                )
                .json(&json!({"content": text, "client": "kip"}))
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
                let r = d.req(&d.phone, Method::GET, &format!("/v1/runs/{run}"));
                if r.send().await.unwrap().json::<Value>().await.unwrap()["state"] != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            run
        }
    };
    let new = || async {
        d.req(&d.phone, Method::POST, "/v1/conversations")
            .json(&json!({"project": d.project}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(get("/v1/looked".into()).await["at"].is_null());
    let looked = d.req(&d.mac, Method::PUT, "/v1/looked").send().await;
    let at = looked.unwrap().json::<Value>().await.unwrap()["at"].clone();
    assert!(at.is_string());
    assert_eq!(get("/v1/looked".into()).await["at"], at, "on every device");

    let packing = new().await;
    let run = say(packing.clone(), "Make a packing list").await;
    let tick = |item: u64| {
        d.req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{packing}/ticks"),
        )
        .json(&json!({"run": run, "item": item, "done": true}))
        .send()
    };
    assert_eq!(tick(0).await.unwrap().status(), 200);
    assert_eq!(tick(2).await.unwrap().status(), 404);
    let history = get(format!("/v1/conversations/{packing}/messages")).await;
    assert_eq!(
        history["ticks"],
        json!([{"run": run, "item": 0, "done": true}])
    );
    // On someone's screen: every app of theirs hears it, and nothing is kept.
    let mut events = d
        .req(&d.mac, Method::GET, "/v1/events")
        .send()
        .await
        .unwrap();
    let see = |conv: String| {
        d.req(
            &d.phone,
            Method::PUT,
            &format!("/v1/conversations/{conv}/seen"),
        )
        .send()
    };
    assert_eq!(see(packing.clone()).await.unwrap().status(), 200);
    assert_eq!(see("conv_nothere".into()).await.unwrap().status(), 404);
    let want = json!({"type": "seen", "conv": packing}).to_string();
    let mut heard = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !heard.contains(&want) {
            let part = events
                .chunk()
                .await
                .unwrap()
                .expect("the stream stays open");
            heard.push_str(&String::from_utf8_lossy(&part));
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no seen event in {heard}"));
    assert_eq!(
        get(format!("/v1/conversations/{packing}/messages")).await,
        history
    );
    // The reply stays as it was written, and the model gets it with the tick.
    assert!(history.to_string().contains("- [ ] Headlamp"));
    say(packing.clone(), "What's left?").await;
    let sent = d
        .script
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(sent.contains("- [x] Headlamp\\n- [ ] Rain shell"), "{sent}");
    let rows = get("/v1/conversations".into()).await;
    let row = rows["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == packing.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["last_state"], "success", "{row}");

    let page = new().await;
    say(page.clone(), "Show me").await;
    let changed = say(page.clone(), "Make it green").await;
    let film = new().await;
    say(film.clone(), "And the film").await;
    let all = get("/v1/made".into()).await;
    let items = all["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "the page is there once: {all}");
    assert_eq!(items[0]["conv"], film.as_str());
    assert_eq!(items[0]["preview"]["path"], "big.mp4");
    assert_eq!(items[1]["run"], changed.as_str());
    assert_eq!(items[1]["title"], "Show me");
    assert!(all["next"].is_null());
    let first = get("/v1/made?limit=1".into()).await;
    let next = first["next"].as_str().unwrap().replace('|', "%7C");
    let second = get(format!("/v1/made?limit=1&before={next}")).await;
    assert_eq!(second["items"][0]["preview"]["path"], "demo/index.html");
    d.stop().await;
}
