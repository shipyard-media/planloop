//! A chat on a Claude subscription, end to end against a stand-in exeat: messages refused for a
//! missing sign-in and sent again after it, what a busy Mac or an outdated image must not turn
//! into, Kip's own tools and their approvals, and which model does a coding job
//! (shipyard-media/kip#142, shipyard-media/exeat#67, planloop#138, #139, #141, #142).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone)]
struct Fake {
    signed_in: bool,
    installed: bool,
    outdated: bool,
    slow: Duration,
    /// How many more looks at the sessions find this one at work, with only `so_far` in its log.
    busy: u32,
    so_far: String,
    exit_code: i64,
    log: String,
    /// A `tools/call` the agent makes through the bridge, and what came back.
    call: Option<Value>,
    result: Option<Value>,
    /// Providers with a key saved.
    providers: Vec<&'static str>,
    /// What a model with a key is asked, and the route it names when it decides one.
    asked: Vec<Value>,
    route: &'static str,
    /// Their GitHub is connected.
    github: bool,
    runs: Vec<Value>,
    updates: Vec<String>,
}

type Shared = Arc<Mutex<Fake>>;

fn fake() -> Shared {
    Arc::new(Mutex::new(Fake {
        signed_in: true,
        installed: true,
        outdated: false,
        slow: Duration::ZERO,
        busy: 0,
        so_far: String::new(),
        exit_code: 0,
        log: "It works.\n".into(),
        call: None,
        result: None,
        providers: vec![],
        asked: vec![],
        route: "chat",
        github: false,
        runs: vec![],
        updates: vec![],
    }))
}

/// What headless Claude Code does with an MCP tool: without an allow rule for the server the
/// call never leaves it (checked with 2.1.356).
fn cli_allows(body: &Value) -> bool {
    let args: Vec<&str> = body["command"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    args.windows(2)
        .any(|w| w[0] == "--allowedTools" && w[1].split(',').any(|t| t == "mcp__planloop"))
}

async fn call_tool(st: Shared, body: Value, call: Value) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let result = if !cli_allows(&body) {
        json!("Claude requested permissions to use this tool, but you haven't granted it yet.")
    } else {
        let sock = body["mcp_bridge_socket"].as_str().unwrap();
        let stream = tokio::net::UnixStream::connect(sock).await.unwrap();
        let (read, mut write) = stream.into_split();
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call});
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let answer = BufReader::new(read).lines().next_line().await.unwrap();
        serde_json::from_str(&answer.unwrap()).unwrap()
    };
    st.lock().unwrap().result = Some(result);
}

async fn answer(st: &Shared, make: impl Fn(&Fake) -> Value) -> Response {
    let slow = st.lock().unwrap().slow;
    tokio::time::sleep(slow).await;
    let body = make(&st.lock().unwrap());
    axum::Json(body).into_response()
}

async fn start_exeat(sock: &Path, st: Shared) {
    let app =
        Router::new()
            .route(
                "/v1/health",
                get(|State(st): State<Shared>| async move {
                    axum::Json(json!({"ok": true, "name": "exeat", "session": "ses_1",
                    "capabilities": ["approvals", "egress.v1", "mcp_bridge", "github_egress"],
                    "egress": {"providers": st.lock().unwrap().providers}}))
                }),
            )
            .route(
                "/v1/connections/github",
                get(|State(st): State<Shared>| async move {
                    axum::Json(if st.lock().unwrap().github {
                        json!({"state": "connected", "account": "example",
                               "repositories": ["example/one", "example/two"]})
                    } else {
                        json!({"state": "disconnected"})
                    })
                }),
            )
            .route(
                "/v1/setup",
                get(|State(st): State<Shared>| async move {
                    answer(&st, |f| {
                        json!({"ready": true, "mcp_bridge": true, "agents": [
                        {"name": "claude", "available": true, "auth": "none",
                         "subscription_signed_in": f.signed_in}]})
                    })
                    .await
                }),
            )
            .route(
                "/v1/addons",
                get(|State(st): State<Shared>| async move {
                    answer(&st, |f| {
                        json!({"addons": [], "agents": [
                        {"name": "claude", "title": "Claude Code", "installed": f.installed,
                         "signed_in": false, "subscription_signed_in": f.signed_in,
                         "outdated": f.outdated}]})
                    })
                    .await
                }),
            )
            .route(
                "/v1/addons/claude/update",
                post(|State(st): State<Shared>| async move {
                    st.lock().unwrap().updates.push("claude".into());
                    axum::Json(json!({"building": true}))
                }),
            )
            .route(
                "/v1/events",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(futures_util::stream::pending::<
                            Result<axum::body::Bytes, std::convert::Infallible>,
                        >()))
                        .unwrap()
                }),
            )
            .route(
                "/v1/sessions",
                get(|State(st): State<Shared>| async move {
                    let mut f = st.lock().unwrap();
                    let busy = f.busy > 0 && !f.runs.is_empty();
                    f.busy -= u32::from(busy);
                    let status = if busy || (f.call.is_some() && f.result.is_none()) {
                        "running"
                    } else {
                        "exited"
                    };
                    let rows: Vec<Value> = (1..=f.runs.len())
                        .map(|n| {
                            json!({"id": format!("sbx_test{n:04}"), "status": status,
                               "agent": "claude", "exit_code": f.exit_code})
                        })
                        .collect();
                    axum::Json(json!({"sessions": rows}))
                })
                .post(
                    |State(st): State<Shared>, axum::Json(body): axum::Json<Value>| async move {
                        let mut f = st.lock().unwrap();
                        f.runs.push(body.clone());
                        if let Some(call) = f.call.clone() {
                            tokio::spawn(call_tool(Arc::clone(&st), body, call));
                        }
                        axum::Json(json!({"id": format!("sbx_test{:04}", f.runs.len()),
                                      "status": "running"}))
                    },
                ),
            )
            .route(
                "/v1/sessions/{id}/log",
                get(
                    |State(st): State<Shared>,
                     axum::extract::Path(id): axum::extract::Path<String>| async move {
                        let f = st.lock().unwrap();
                        let n: usize = id.trim_start_matches("sbx_test").parse().unwrap();
                        // The one that reviews a coding job is asked for a verdict.
                        let review = f.runs[n - 1]["prompt"]
                            .as_str()
                            .is_some_and(|p| p.contains("\"verdict\""));
                        let log = if review {
                            r#"{"verdict":"approve","summary":"Green.","blockers":[]}"#.to_string()
                        } else if f.busy > 0 {
                            f.so_far.clone()
                        } else {
                            f.log.clone()
                        };
                        ([("content-type", "text/plain")], log)
                    },
                ),
            )
            .route(
                "/v1/egress/{provider}/v1/models",
                get(|| async { axum::Json(json!({"data": []})) }),
            )
            .route(
                "/v1/egress/{provider}/{*rest}",
                post(
                    |State(st): State<Shared>, axum::Json(body): axum::Json<Value>| async move {
                        let mut f = st.lock().unwrap();
                        let deciding = body["messages"][0]["content"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("Decide how"));
                        let text = if deciding {
                            f.route
                        } else {
                            "The chat's own model."
                        };
                        f.asked.push(body);
                        let chunk = json!({"choices": [{"index": 0, "delta": {"content": text},
                                                        "finish_reason": "stop"}]});
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                        )
                    },
                ),
            )
            .with_state(st);
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
}

struct Daemon {
    socket: std::path::PathBuf,
    stop: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        let paths = Paths::under(root);
        let socket = paths.socket.clone();
        let (stop, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
            let _ = rx.await;
        }));
        for _ in 0..800 {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Daemon {
            socket,
            stop,
            handle,
        }
    }

    async fn call(&self, method: &'static str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (sock, path) = (self.socket.clone(), path.to_string());
        tokio::task::spawn_blocking(move || {
            Client::new(sock)
                .request(method, &path, body.as_ref())
                .unwrap()
        })
        .await
        .unwrap()
    }

    /// Sends a message the way Kip does and waits for its run to end.
    async fn send(&self, conv: &str, body: Value) -> Value {
        let (status, receipt) = self
            .call(
                "POST",
                &format!("/v1/conversations/{conv}/messages"),
                Some(body),
            )
            .await;
        assert_eq!(status, 202, "{receipt}");
        let run = receipt["run"].as_str().unwrap().to_string();
        for _ in 0..600 {
            let (_, r) = self.call("GET", &format!("/v1/runs/{run}"), None).await;
            if !matches!(r["state"].as_str(), Some("running" | "queued")) {
                let mut r = r;
                r["id"] = json!(run);
                return r;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let (_, asks) = self.call("GET", "/v1/approvals", None).await;
        panic!("run {run} did not finish: {asks}");
    }

    async fn conversation(&self) -> String {
        let (_, c) = self
            .call(
                "POST",
                "/v1/conversations",
                Some(json!({"alias": "agent/claude/claude-sonnet-5-5"})),
            )
            .await;
        c["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{c}"))
            .to_string()
    }

    async fn messages(&self, conv: &str) -> Vec<Value> {
        let (_, m) = self
            .call("GET", &format!("/v1/conversations/{conv}/messages"), None)
            .await;
        m["messages"].as_array().unwrap().clone()
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(10), self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn home(st: &Shared) -> tempfile::TempDir {
    home_with(st, "").await
}

async fn home_with(st: &Shared, more: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("exeat.sock");
    start_exeat(&sock, st.clone()).await;
    // SAFETY: every test here holds ENV_LOCK for its whole life.
    unsafe { std::env::set_var("EXEAT_SOCKET", &sock) };
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: {{ base_url: \"http://127.0.0.1:9/v1\", model: m }}\nconversations:\n  auto_title: false\n{more}"),
    )
    .unwrap();
    dir
}

fn error_of(run: &Value) -> &str {
    run["error"].as_str().unwrap_or_default()
}

fn says(messages: &[Value], role: &str) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m["role"] == role && m["kind"].is_null())
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// The login only stops working once the run has started, so the message is accepted (202),
/// then its run fails. That is what Kip sees, and it sends the same message again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_refused_for_sign_in_runs_when_sent_again() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    {
        let mut f = st.lock().unwrap();
        f.exit_code = 1;
        f.log = "Invalid API key \u{b7} Please run /login\n".into();
    }
    let hello = json!({"content": "Hello", "client_message_id": "msg-1"});
    let refused = d.send(&conv, hello.clone()).await;
    assert_eq!(refused["state"], "error", "{refused}");
    assert!(error_of(&refused).contains("is not signed in"), "{refused}");

    {
        let mut f = st.lock().unwrap();
        f.exit_code = 0;
        f.log = "It works.\n".into();
    }
    let sent = d.send(&conv, hello.clone()).await;
    assert_ne!(
        sent["id"], refused["id"],
        "the retry got the refused run back"
    );
    assert_eq!(sent["state"], "success", "{sent}");
    let messages = d.messages(&conv).await;
    assert_eq!(says(&messages, "user"), ["Hello"], "{messages:?}");
    assert!(
        says(&messages, "assistant")
            .last()
            .unwrap()
            .contains("It works."),
        "{messages:?}"
    );

    // Once it ran, the same id is the same message again: no second answer.
    let again = d.send(&conv, hello).await;
    assert_eq!(again["id"], sent["id"]);
    assert_eq!(st.lock().unwrap().runs.len(), 2);
    d.stop().await;
}

/// Someone on a Claude plan needs no search key: Claude Code's own search is part of the plan
/// (kip#201). A person who turned web search off has it off here too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_plan_searches_with_its_own_tool() {
    let _g = ENV_LOCK.lock().await;
    for (config, searches) in [
        ("", true),
        ("tools:\n  approvals: {web.search: deny}\n", false),
    ] {
        let st = fake();
        let dir = home_with(&st, config).await;
        let d = Daemon::start(dir.path()).await;
        let conv = d.conversation().await;
        let sent = d
            .send(&conv, json!({"content": "When is high tide today?"}))
            .await;
        assert_eq!(sent["state"], "success", "{sent}");
        let run = st.lock().unwrap().runs[0].clone();
        let args: Vec<&str> = run["command"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let allowed = args
            .windows(2)
            .any(|w| w == ["--allowedTools", "WebSearch"]);
        assert_eq!(allowed, searches, "{args:?}");
        assert!(!args.iter().any(|a| a.contains("WebFetch")), "{args:?}");
        let prompt = run["prompt"].as_str().unwrap();
        assert!(
            !prompt.contains("web__search"),
            "the search that needs a key isn't offered beside it"
        );
        d.stop().await;
    }
}

/// Refused before anything started, with a photo on the message and a restart in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_message_keeps_its_attachment_across_a_restart() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let att = {
        let (sock, conv) = (d.socket.clone(), conv.clone());
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
            let bytes = b"subtotal 240.00";
            write!(s, "POST /v1/conversations/{conv}/attachments?name=receipt.txt HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
            s.write_all(bytes).unwrap();
            let mut text = String::new();
            s.read_to_string(&mut text).unwrap();
            let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
            body["id"].as_str().unwrap().to_string()
        })
        .await
        .unwrap()
    };
    // The list planloopd holds still says signed in, so it accepts the message; the look it
    // takes before running it says otherwise.
    tokio::time::sleep(Duration::from_secs(31)).await;
    st.lock().unwrap().signed_in = false;
    let body = json!({"content": "Split this", "attachments": [att], "client_message_id": "msg-2"});
    let refused = d.send(&conv, body.clone()).await;
    assert!(error_of(&refused).contains("not signed in"), "{refused}");
    assert!(st.lock().unwrap().runs.is_empty());
    d.stop().await;

    st.lock().unwrap().signed_in = true;
    let d = Daemon::start(dir.path()).await;
    let sent = d.send(&conv, body).await;
    assert_ne!(sent["id"], refused["id"]);
    assert_eq!(sent["state"], "success", "{sent}");
    let messages = d.messages(&conv).await;
    let user: Vec<&Value> = messages.iter().filter(|m| m["role"] == "user").collect();
    assert_eq!(user.len(), 1, "{messages:?}");
    assert_eq!(
        user[0]["attachments"][0]["name"], "receipt.txt",
        "{messages:?}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_answer_or_a_missing_agent_is_never_a_missing_sign_in() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home(&st).await;
    // A Mac that just built an image: right after an update, nothing is known yet and
    // exeat takes longer than a list would wait.
    st.lock().unwrap().slow = Duration::from_secs(3);
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let run = d.send(&conv, json!({"content": "Hello"})).await;
    assert_eq!(run["state"], "success", "{run}");
    d.stop().await;

    {
        let mut f = st.lock().unwrap();
        f.slow = Duration::ZERO;
        f.installed = false;
    }
    let d = Daemon::start(dir.path()).await;
    let (status, refusal) = d
        .call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(json!({"content": "Hello again"})),
        )
        .await;
    let words = if status == 202 {
        let run = refusal["run"].as_str().unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (_, r) = d.call("GET", &format!("/v1/runs/{run}"), None).await;
        error_of(&r).to_string()
    } else {
        refusal["error"].as_str().unwrap_or_default().to_string()
    };
    assert!(words.contains("isn't added"), "{words}");
    assert!(!words.contains("not signed in"), "{words}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_clis_own_notices_stay_out_of_the_reply() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().log = "Permission deny rule \"SomethingOld\" matches no known tool \u{2014} check for typos.\n\nHello! Yes, I'm here.\n".into();
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let run = d.send(&conv, json!({"content": "Hello"})).await;
    assert_eq!(run["state"], "success", "{run}");
    let messages = d.messages(&conv).await;
    assert_eq!(
        says(&messages, "assistant"),
        ["Hello! Yes, I'm here."],
        "{messages:?}"
    );
    // And planloopd no longer names a tool the CLI doesn't have.
    let args = st.lock().unwrap().runs[0]["command"].to_string();
    assert!(!args.contains("MultiEdit"), "{args}");
    d.stop().await;
}

/// A chat answered by a Claude subscription gets a short name after its first reply, made
/// without another model call: the CLI ran once, and no paid model was asked (#144).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_chat_gets_a_short_title_without_another_model_call() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().log = "Here is a plan for the trip.\n".into();
    let dir = home(&st).await;
    let config = dir.path().join("config.yaml");
    let yaml = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        yaml.replace("auto_title: false", "auto_title: true"),
    )
    .unwrap();
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let run = d
        .send(
            &conv,
            json!({"content": "Hey Kip, can you plan a weekend trip to Big Sur for two? We like hiking."}),
        )
        .await;
    assert_eq!(run["state"], "success", "{run}");
    let paths = Paths::under(dir.path());
    let mut title = None;
    for _ in 0..50 {
        title = planloopd::conversations::read_meta(&paths, &conv).auto_title;
        if title.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(title.as_deref(), Some("Plan a weekend trip to Big Sur"));
    assert_eq!(st.lock().unwrap().runs.len(), 1, "no extra agent turn");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outdated_agent_is_updated_once_and_answers_without_a_broken_tool_server() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().outdated = true;
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    for _ in 0..2 {
        let run = d.send(&conv, json!({"content": "Hello"})).await;
        assert_eq!(run["state"], "success", "{run}");
        let _ = d.call("GET", "/v1/models", None).await;
    }
    {
        let f = st.lock().unwrap();
        assert_eq!(f.updates, ["claude"]);
        let body = &f.runs[0];
        assert!(body["mcp_bridge_socket"].is_null(), "{body}");
        assert!(
            !body["command"].to_string().contains("mcp-config"),
            "{body}"
        );
        assert!(
            body["prompt"]
                .as_str()
                .unwrap()
                .contains("Kip is finishing an update"),
            "{body}"
        );
    }

    st.lock().unwrap().outdated = false;
    let _ = d.call("GET", "/v1/models", None).await;
    let run = d.send(&conv, json!({"content": "Hello"})).await;
    assert_eq!(run["state"], "success", "{run}");
    let last = st.lock().unwrap().runs.last().unwrap().clone();
    assert!(last["mcp_bridge_socket"].is_string(), "{last}");
    assert!(!last["prompt"]
        .as_str()
        .unwrap()
        .contains("finishing an update"));
    d.stop().await;
}

/// A Mac with a Claude plan and an OpenRouter key, whose chats run on a light OpenRouter model.
async fn home_on_a_light_model(st: &Shared) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    st.lock().unwrap().providers = vec!["openrouter"];
    let dir = home(st).await;
    let mcp = dir.path().join("exeat-mcp.py");
    std::fs::write(&mcp, EXEAT_MCP).unwrap();
    std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "schema: 1\nmodels:\n  default: openrouter/light\n  aliases:\n    openrouter/light: {{ via: exeat, provider: openrouter, model: deepseek/deepseek-v4.1-flash }}\n    openrouter/strong: {{ via: exeat, provider: openrouter, model: anthropic/claude-opus-4.5 }}\nconversations:\n  auto_title: false\n  route_decider: true\nexeat:\n  tools:\n    project: \"{}\"\n    command: \"{}\"\n",
            dir.path().display(),
            mcp.display()
        ),
    )
    .unwrap();
    dir
}

async fn default_chat(d: &Daemon) -> String {
    let (_, c) = d.call("POST", "/v1/conversations", Some(json!({}))).await;
    // Kip asks for the models when it opens, so the Mac's agents are known by then.
    d.call("GET", "/v1/models", None).await;
    c["id"].as_str().unwrap().to_string()
}

fn offers(root: &Path, conv: &str) -> Vec<Value> {
    let path = root.join("sessions").join(conv).join("trace.jsonl");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "model.offer")
        .collect()
}

fn from_kip(text: &str) -> Value {
    json!({"content": text, "client": "kip"})
}

/// The questions the small model was asked about a message, in order.
fn decisions(st: &Shared) -> Vec<String> {
    let f = st.lock().unwrap();
    f.asked
        .iter()
        .filter(|b| {
            b["messages"][0]["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("Decide how"))
        })
        .map(|b| b["messages"][1]["content"].as_str().unwrap().to_string())
        .collect()
}

/// Puts a small program in the chat's own folder, as when it was made or brought there before.
fn put_code_in(root: &Path, conv: &str) {
    let src = Paths::under(root).workspaces().join(conv).join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.py"), "import till\ntill.run()\n").unwrap();
    std::fs::write(src.join("till.py"), "def run(): pass\n").unwrap();
}

/// kip#220: a request to read code is the coding agent's, on the plan, in the same chat, with
/// no project folder. The chat keeps its model, and a failing agent gives the job back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reading_code_goes_to_the_plan_and_the_chat_keeps_its_model() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home_on_a_light_model(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = default_chat(&d).await;
    put_code_in(dir.path(), &conv);
    let alias = async |text: &str| {
        let run = d.send(&conv, from_kip(text)).await;
        assert_eq!(run["state"], "success", "{run}");
        run["alias"].as_str().unwrap().to_string()
    };

    // What build 187 missed. Its words are enough: no model is asked first.
    let first = "Read every source file and tell me how it fits together.";
    assert_eq!(alias(first).await, "agent/claude");
    assert!(st.lock().unwrap().asked.is_empty());
    assert_eq!(says(&d.messages(&conv).await, "assistant"), ["It works."]);
    let (_, steps) = d
        .call("GET", &format!("/v1/conversations/{conv}/messages"), None)
        .await;
    assert!(
        steps.to_string().contains("\"by\":\"Claude Code\""),
        "{steps}"
    );
    assert!(offers(dir.path(), &conv).is_empty());

    // Thanks and quick questions stay with the chat's model; thanks isn't even asked about.
    assert_eq!(alias("Thanks!").await, "openrouter/light");
    assert_eq!(decisions(&st).len(), 0);
    assert_eq!(
        alias("What's a good tip on $240?").await,
        "openrouter/light"
    );
    assert_eq!(decisions(&st).len(), 1);

    // No word on a list: the small model knows it's about the code, also in what follows.
    st.lock().unwrap().route = "read_code";
    assert_eq!(
        alias("What happens when somebody pays?").await,
        "agent/claude"
    );
    assert_eq!(alias("And after that?").await, "agent/claude");
    let asked = decisions(&st);
    assert!(asked[1].contains("has source code in it"), "{asked:?}");
    assert!(
        asked[2].contains("before it was read_code: What happens when somebody pays?"),
        "{asked:?}"
    );
    assert_eq!(alias("Yes, go on").await, "agent/claude");
    assert_eq!(decisions(&st).len(), 3, "a yes carries on by itself");

    // The agent can't take it (its plan's limit): the chat's own model answers, and the next
    // one doesn't wait for the agent again.
    {
        let mut f = st.lock().unwrap();
        f.exit_code = 1;
        f.log = "Claude usage limit reached.\n".into();
    }
    let before = st.lock().unwrap().runs.len();
    for _ in 0..2 {
        assert_eq!(alias(first).await, "openrouter/light");
    }
    assert_eq!(st.lock().unwrap().runs.len(), before + 1);
    assert!(
        offers(dir.path(), &conv).is_empty(),
        "nothing paid instead of a plan at its limit"
    );

    // Another client's messages are left alone.
    st.lock().unwrap().exit_code = 0;
    let other = default_chat(&d).await;
    put_code_in(dir.path(), &other);
    let run = d.send(&other, json!({"content": first})).await;
    assert_eq!(run["alias"], "openrouter/light", "{run}");
    d.stop().await;
}

/// kip#220: "my repos" with no code anywhere: Kip asks for it. With GitHub connected the plan
/// reads them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_that_is_nowhere_is_asked_for() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home_on_a_light_model(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = default_chat(&d).await;
    let ask = "Get to know my repos and tell me how they fit together";

    let run = d.send(&conv, from_kip(ask)).await;
    assert_eq!(run["alias"], "openrouter/light", "{run}");
    assert!(st.lock().unwrap().runs.is_empty(), "nothing to read there");
    let told = st.lock().unwrap().asked.last().unwrap()["messages"].to_string();
    assert!(told.contains("connect GitHub in Settings"), "{told}");
    // The note is for the model: the person's message stays as they wrote it.
    assert_eq!(says(&d.messages(&conv).await, "user"), [ask]);
    d.send(&conv, from_kip("What's a good tip on $240?")).await;
    let told = st.lock().unwrap().asked.last().unwrap()["messages"].to_string();
    assert!(!told.contains("connect GitHub in Settings"), "{told}");

    st.lock().unwrap().github = true;
    let run = d.send(&conv, from_kip(ask)).await;
    assert_eq!(run["alias"], "agent/claude", "{run}");
    // A link says where the code is.
    st.lock().unwrap().github = false;
    let other = default_chat(&d).await;
    let link = "Explain https://github.com/example/one to me";
    let run = d.send(&other, from_kip(link)).await;
    assert_eq!(run["alias"], "agent/claude", "{run}");
    d.stop().await;
}

/// kip#220: hard work goes to the plan without a card, unless the person picked the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hard_work_goes_to_the_plan_unless_the_model_was_picked() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home_on_a_light_model(&st).await;
    let d = Daemon::start(dir.path()).await;
    let hard = "Compare these two offers over ten years, with taxes and stock";

    let conv = default_chat(&d).await;
    let run = d.send(&conv, from_kip("What's a good tip on $240?")).await;
    assert_eq!(run["alias"], "openrouter/light", "{run}");
    st.lock().unwrap().route = "hard_work";
    let run = d.send(&conv, from_kip(hard)).await;
    assert_eq!(run["alias"], "agent/claude", "{run}");
    assert!(offers(dir.path(), &conv).is_empty());
    // One question to decide each, and the plan answered the second: nothing else was asked.
    assert_eq!(st.lock().unwrap().asked.len(), 3);
    // What follows is understood with it.
    d.send(&conv, from_kip("And over twenty?")).await;
    let asked = decisions(&st);
    assert!(
        asked[2].contains("before it was hard_work: Compare these two"),
        "{asked:?}"
    );

    // Picked for the chat, or for the message: it stays, without a card.
    let picked = default_chat(&d).await;
    let path = format!("/v1/conversations/{picked}/model");
    let (status, _) = d
        .call("PUT", &path, Some(json!({"alias": "openrouter/light"})))
        .await;
    assert_eq!(status, 200);
    let run = d.send(&picked, from_kip(hard)).await;
    assert_eq!(run["alias"], "openrouter/light", "{run}");
    assert!(offers(dir.path(), &picked).is_empty());
    // The default again: Kip decides again.
    d.call("PUT", &path, Some(json!({"alias": null}))).await;
    let run = d.send(&picked, from_kip(hard)).await;
    assert_eq!(run["alias"], "agent/claude", "{run}");

    // A strong model does hard work itself.
    let (status, _) = d
        .call(
            "PUT",
            "/v1/models/default",
            Some(json!({"alias": "openrouter/strong"})),
        )
        .await;
    assert_eq!(status, 200);
    let strong = default_chat(&d).await;
    let run = d.send(&strong, from_kip(hard)).await;
    assert_eq!(run["alias"], "openrouter/strong", "{run}");
    d.stop().await;
}

/// kip#220: a photo the chat's model can't see goes to a plan that can, also when the model was
/// picked: it couldn't answer at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_photo_the_model_cannot_see_goes_to_the_plan() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home_on_a_light_model(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = default_chat(&d).await;
    let path = format!("/v1/conversations/{conv}/model");
    d.call("PUT", &path, Some(json!({"alias": "openrouter/light"})))
        .await;
    let (sock, at) = (d.socket.clone(), conv.clone());
    let att = tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0";
        write!(s, "POST /v1/conversations/{at}/attachments?name=boat.png HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n", png.len()).unwrap();
        s.write_all(png).unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        body["id"].as_str().unwrap_or_else(|| panic!("{body}")).to_string()
    })
    .await
    .unwrap();
    let body =
        json!({"content": "What kind of boat is this?", "client": "kip", "attachments": [att]});
    let run = d.send(&conv, body).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(run["alias"], "agent/claude", "{run}");
    assert!(offers(dir.path(), &conv).is_empty());
    d.stop().await;
}

/// kip#220: with no plan, a model that costs more is only suggested, once, after the answer.
/// Not taken, it stays away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_that_costs_more_is_suggested_once_after_the_answer() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().signed_in = false;
    let dir = home_on_a_light_model(&st).await;
    let d = Daemon::start(dir.path()).await;
    let hard = from_kip("Compare these two offers over ten years, with taxes and stock");

    // An ordinary question first: nothing.
    let conv = default_chat(&d).await;
    d.send(&conv, from_kip("What's a good tip on $240?")).await;
    assert!(offers(dir.path(), &conv).is_empty());

    st.lock().unwrap().route = "hard_work";
    let run = d.send(&conv, hard.clone()).await;
    assert_eq!(run["state"], "success", "{run}");
    assert_eq!(run["alias"], "openrouter/light", "never switched by itself");
    let cards = offers(dir.path(), &conv);
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0]["alias"], "openrouter/strong");
    assert_eq!(cards[0]["suggested"], true);
    assert_eq!(cards[0]["why"], "hard");
    assert_eq!(cards[0]["on_plan"], false);
    assert_eq!(cards[0]["costs_more"], true);

    // It is there when the chat is opened again, until Not Now.
    let history = format!("/v1/conversations/{conv}/messages");
    let (_, h) = d.call("GET", &history, None).await;
    assert_eq!(h["model_offer"]["tc"], cards[0]["tc"], "{h}");
    let put_away = format!(
        "/v1/conversations/{conv}/model-offers/{}/dismiss",
        cards[0]["tc"].as_str().unwrap()
    );
    assert_eq!(d.call("POST", &put_away, None).await.0, 200);
    let (_, h) = d.call("GET", &history, None).await;
    assert!(h["model_offer"].is_null(), "{h}");

    // Once per chat, and not in the next one either: it wasn't taken.
    d.send(&conv, hard.clone()).await;
    assert_eq!(offers(dir.path(), &conv).len(), 1);
    let next = default_chat(&d).await;
    d.send(&next, hard.clone()).await;
    assert!(offers(dir.path(), &next).is_empty());

    // No extra question was asked: one to decide and one to answer, per message.
    assert_eq!(st.lock().unwrap().asked.len(), 8);
    d.stop().await;
}

fn reminder() -> Value {
    json!({"name": "schedule__add", "arguments": {"kind": "reminder", "text": "stretch", "at": "2030-01-01T09:00"}})
}

/// planloop#141: every one of Kip's tools was refused by the CLI before planloopd saw the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reminder_asked_for_in_a_claude_chat_is_set() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().call = Some(reminder());
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let run = d
        .send(
            &conv,
            json!({"content": "Remind me in 3 minutes to stretch", "client": "kip"}),
        )
        .await;
    assert_eq!(run["state"], "success", "{run}");
    let result = st.lock().unwrap().result.clone().unwrap();
    assert_eq!(result["result"]["isError"], false, "{result}");
    let (_, items) = d.call("GET", "/v1/schedule", None).await;
    assert!(items.to_string().contains("stretch"), "{items}");
    d.stop().await;
}

/// Letting the CLI call Kip's tools approves none of them: the person is still asked, and
/// Don't Allow still stops the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_that_needs_a_yes_still_asks_in_a_claude_chat() {
    let _g = ENV_LOCK.lock().await;
    for allow in [false, true] {
        let st = fake();
        st.lock().unwrap().call = Some(reminder());
        let dir = home_with(&st, "tools:\n  approvals:\n    schedule.add: ask\n").await;
        let d = Daemon::start(dir.path()).await;
        let conv = d.conversation().await;
        let sending = d.send(
            &conv,
            json!({"content": "Remind me to stretch", "client": "kip"}),
        );
        let deciding = async {
            for _ in 0..200 {
                let (_, list) = d.call("GET", "/v1/approvals", None).await;
                let pending = list["approvals"].as_array().or(list.as_array()).cloned();
                if let Some(a) = pending.as_ref().and_then(|l| l.first()) {
                    assert!(st.lock().unwrap().result.is_none(), "ran before the answer");
                    let (_, items) = d.call("GET", "/v1/schedule", None).await;
                    assert!(!items.to_string().contains("stretch"), "{items}");
                    let verb = if allow { "approve" } else { "deny" };
                    let path = format!("/v1/approvals/{}/{verb}", a["id"].as_str().unwrap());
                    let (status, r) = d.call("POST", &path, Some(json!({}))).await;
                    assert!(status < 300, "{r}");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            panic!("nobody was asked");
        };
        let (run, ()) = tokio::join!(sending, deciding);
        assert_eq!(run["state"], "success", "{run}");
        let result = st.lock().unwrap().result.clone().unwrap();
        assert_eq!(result["result"]["isError"], !allow, "{result}");
        let (_, items) = d.call("GET", "/v1/schedule", None).await;
        assert_eq!(items.to_string().contains("stretch"), allow, "{items}");
        d.stop().await;
    }
}

/// Enough of `exeat mcp` for a coding job: read, write and run a command in the project folder.
const EXEAT_MCP: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys
args = sys.argv[1:]
root = args[args.index("--project") + 1] if "--project" in args else os.getcwd()
def tool(name, *props):
    return {"name": name, "description": name, "inputSchema": {"type": "object",
            "properties": {p: {"type": "string"} for p in props}, "required": list(props)}}
def call(name, a):
    if name == "exec":
        p = subprocess.run(["sh", "-c", a["command"]], cwd=root, capture_output=True, text=True)
        out = p.stdout if not p.stdout or p.stdout.endswith("\n") else p.stdout + "\n"
        err = "[stderr]\n" + p.stderr if p.stderr.strip() else ""
        return f"exit code {p.returncode}\n{out}{err}", p.returncode != 0
    path = os.path.join(root, a["path"].lstrip("/"))
    try:
        if name == "write":
            os.makedirs(os.path.dirname(path), exist_ok=True)
            open(path, "w").write(a["content"])
            return "wrote", False
        return open(path).read(), False
    except OSError as e:
        return f"error: {e}", True
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
             "serverInfo": {"name": "exeat", "version": "0"}}
    elif m.get("method") == "tools/list":
        r = {"tools": [tool("read", "path"), tool("write", "path", "content"), tool("exec", "command")]}
    elif m.get("method") == "tools/call":
        text, bad = call(m["params"]["name"], m["params"].get("arguments", {}))
        r = {"content": [{"type": "text", "text": text}], "isError": bad}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

/// planloop#142: changing something Kip just made is a coding job. With an xAI key saved, xAI
/// planned it, and a key that no longer works broke the chat.
/// Claude Code's output for a turn: a string is something it wrote, `None` a tool it used.
fn stream(parts: &[Option<&str>]) -> String {
    let event = |e: Value| json!({"type": "stream_event", "parent_tool_use_id": null, "event": e});
    let mut lines = vec![json!({"type": "system", "subtype": "init"})];
    for (i, part) in parts.iter().enumerate() {
        match part {
            Some(text) => {
                lines.push(event(json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}})));
                for piece in text.split_inclusive(' ') {
                    lines.push(event(json!({"type": "content_block_delta", "index": 0,
                        "delta": {"type": "text_delta", "text": piece}})));
                }
                lines.push(json!({"type": "assistant", "parent_tool_use_id": null,
                    "message": {"content": [{"type": "text", "text": text}]}}));
            }
            None => {
                let id = format!("toolu_{i}");
                let call = json!({"type": "tool_use", "id": id, "name": "Read",
                    "input": {"file_path": "/work/README.md"}});
                lines.push(event(
                    json!({"type": "content_block_start", "index": 1, "content_block": call}),
                ));
                lines.push(json!({"type": "assistant", "parent_tool_use_id": null,
                    "message": {"content": [call]}}));
                lines.push(json!({"type": "user", "parent_tool_use_id": null,
                    "message": {"content": [{"type": "tool_result", "tool_use_id": id}]}}));
            }
        }
    }
    let last = parts.last().copied().flatten().unwrap_or("");
    lines.push(json!({"type": "result", "subtype": "success", "is_error": false, "result": last}));
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// kip#215: what Claude says before it starts working is a message of its own, live and in the
/// history, and the answer comes after it without repeating it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_line_before_the_work_is_a_message_of_its_own() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let line = "I'll read through this codebase and get back to you.";
    let answer = "It's a small web app.\n\nThe pages are in one folder.";
    let cases: [(&[Option<&str>], &[&str]); 4] = [
        (&[Some(line), None, None, Some(answer)], &[line, answer]),
        // A simple question: only the answer.
        (&[Some("Paris.")], &["Paris."]),
        // Work without a line before it: only the answer.
        (&[None, Some(answer)], &[answer]),
        // It said it all before its last tool: nothing is added, and nothing repeats.
        (&[Some(answer), None], &[answer]),
    ];
    for (parts, want) in cases {
        st.lock().unwrap().log = stream(parts);
        let conv = d.conversation().await;
        let (sock, about) = (d.socket.clone(), conv.clone());
        let live = tokio::task::spawn_blocking(move || {
            let mut events = Client::new(sock).events(&format!("conv={about}")).unwrap();
            let mut got = Vec::new();
            while let Some(Ok(e)) = events.next() {
                let over = e["type"] == "run"
                    && !matches!(e["run"]["state"].as_str(), Some("running" | "queued"));
                if e["type"] == "message" && e["role"] == "assistant" {
                    got.push(e);
                }
                if over {
                    break;
                }
            }
            got
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let run = d
            .send(
                &conv,
                json!({"content": "Get to know this codebase", "client": "kip"}),
            )
            .await;
        assert_eq!(run["state"], "success", "{run}");
        let messages = d.messages(&conv).await;
        assert_eq!(says(&messages, "assistant"), want, "{messages:?}");
        // The line, and nothing else, says it can go once the answer is there (kip#225).
        let opening = |m: &Value| (m["content"] == line).then_some(true);
        for m in messages.iter().filter(|m| m["role"] == "assistant") {
            assert_eq!(m["opening"].as_bool(), opening(m), "{m}");
        }
        // Live: each message streams, then its whole text closes it.
        let live = live.await.unwrap();
        let mut streamed = String::new();
        let mut closed = Vec::new();
        for e in &live {
            assert!(!e.to_string().contains('\u{e215}'), "{e}");
            if let Some(delta) = e["delta"].as_str() {
                streamed.push_str(delta);
            } else {
                assert_eq!(streamed.trim(), e["content"], "{live:?}");
                assert_eq!(e["opening"].as_bool(), opening(e), "{e}");
                closed.push(e["content"].as_str().unwrap().to_string());
                streamed.clear();
            }
        }
        assert_eq!(closed, want, "{live:?}");
        assert_eq!(streamed, "");
    }
    // Claude is told to write the line, for Kip and not for Planloop's own CLI.
    let conv = d.conversation().await;
    d.send(&conv, json!({"content": "Hello"})).await;
    let runs = st.lock().unwrap().runs.clone();
    let told = |r: &Value| {
        r["prompt"]
            .as_str()
            .unwrap()
            .ends_with("skip it and just answer.]")
    };
    assert!(told(&runs[0]), "{}", runs[0]["prompt"]);
    assert!(!told(runs.last().unwrap()));
    d.stop().await;
}

/// kip#215: Claude can go to work without the line it was asked for. Then Kip says a simpler one,
/// once, while the work goes on. Never in the wrong language.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_works_in_silence_still_gets_a_line() {
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    let dir = home(&st).await;
    let d = Daemon::start(dir.path()).await;
    let answer = "It's a small web app.";
    let ask = "Go look at this codebase and get to know it";
    let cases: [(&str, usize, Vec<&str>); 3] = [
        (
            ask,
            4,
            vec!["I'll look through the code and get back to you.", answer],
        ),
        // One quick look isn't long work.
        (ask, 1, vec![answer]),
        ("Mira este código", 4, vec![answer]),
    ];
    for (ask, tools, want) in cases {
        let mut parts = vec![None; tools];
        parts.push(Some(answer));
        let log = stream(&parts);
        {
            let mut f = st.lock().unwrap();
            f.so_far = log
                .lines()
                .take_while(|l| !l.contains("\"type\":\"text\""))
                .map(|l| format!("{l}\n"))
                .collect();
            f.log = log;
            f.busy = 3;
        }
        let conv = d.conversation().await;
        let run = d
            .send(&conv, json!({"content": ask, "client": "kip"}))
            .await;
        assert_eq!(run["state"], "success", "{run}");
        let messages = d.messages(&conv).await;
        assert_eq!(says(&messages, "assistant"), want, "{messages:?}");
        let marked = messages.iter().filter(|m| m["opening"] == true).count();
        assert_eq!(marked, want.len() - 1, "{messages:?}");
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_a_page_in_a_claude_chat_stays_on_claude() {
    use std::os::unix::fs::PermissionsExt;
    let _g = ENV_LOCK.lock().await;
    let st = fake();
    st.lock().unwrap().providers = vec!["xai"];
    st.lock().unwrap().log =
        "## Goal\nGreen letters.\n\n## Deliverables\n- `index.html`\n\n## Steps\n- [ ] Change the color\n"
            .into();
    let bin = tempfile::tempdir().unwrap();
    let mcp = bin.path().join("exeat-mcp.py");
    std::fs::write(&mcp, EXEAT_MCP).unwrap();
    std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
    let more = format!(
        "exeat:\n  tools:\n    project: \"{}\"\n    command: \"{}\"\n",
        bin.path().display(),
        mcp.display()
    );
    let dir = home_with(&st, &more).await;
    let d = Daemon::start(dir.path()).await;
    let conv = d.conversation().await;
    let page = dir.path().join("workspaces").join(&conv).join("index.html");
    std::fs::create_dir_all(page.parent().unwrap()).unwrap();
    std::fs::write(&page, "<h1>Hello</h1>").unwrap();

    let ask = "Change the letters to green. Then tell me the full path of the file you changed and the first heading in it.";
    let run = d
        .send(
            &conv,
            json!({"content": ask, "client": "kip", "workflow": "auto"}),
        )
        .await;

    assert_eq!(run["state"], "success", "{run}");
    // Done on the Claude subscription, never by a provider with a key. In the chat's own
    // folder a change is one turn, not plan, code and review (receipt test, Dec 22).
    let agents: Vec<Value> = st
        .lock()
        .unwrap()
        .runs
        .iter()
        .map(|r| r["agent"].clone())
        .collect();
    assert_eq!(agents, ["claude"], "{run}");
    d.stop().await;
}
