//! End-to-end tests: planloopd in-process on a temp root, a mock OpenAI-compatible server on
//! 127.0.0.1, and the real `planloop` client library over the Unix socket.
//! Every trace written is replayed through the M1 contract validator.

use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::{validate_front_matter, validate_trace_replay, FrontMatterKind};
use planloopd::paths::Paths;
use planloopd::{serve, serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

// ---------- mock model server ----------

#[derive(Clone, Default)]
struct MockState {
    requests: Arc<Mutex<Vec<(bool, Value)>>>, // (had Authorization header, body)
    strict: Arc<AtomicBool>,
    hold_started: Arc<tokio::sync::Notify>,
    hold_release: Arc<tokio::sync::Notify>,
}

struct Mock {
    base_url: String,
    state: MockState,
}

impl Mock {
    fn requests(&self) -> Vec<(bool, Value)> {
        self.state.requests.lock().unwrap().clone()
    }
    fn last_messages(&self) -> Vec<Value> {
        self.requests().last().unwrap().1["messages"]
            .as_array()
            .unwrap()
            .clone()
    }
    async fn wait_hold(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.state.hold_started.notified())
            .await
            .expect("mock never reached HOLD");
    }
    fn release_hold(&self) {
        self.state.hold_release.notify_one();
    }
}

fn sse(chunks: Vec<Value>) -> Vec<Result<Bytes, Infallible>> {
    let mut out: Vec<Result<Bytes, Infallible>> = chunks
        .into_iter()
        .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
        .collect();
    out.push(Ok(Bytes::from("data: [DONE]\n\n")));
    out
}

fn delta(s: &str) -> Value {
    json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":s},"finish_reason":null}]})
}

async fn completions(State(st): State<MockState>, headers: HeaderMap, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap();
    st.requests
        .lock()
        .unwrap()
        .push((headers.contains_key("authorization"), v.clone()));
    if st.strict.load(Ordering::SeqCst) && v.get("stream_options").is_some() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error":{"message":"unknown field stream_options"}})),
        )
            .into_response();
    }
    let last = v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    let event_stream = |chunks: Vec<Result<Bytes, Infallible>>| {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap()
    };
    let naming = v["messages"][0]["content"]
        .as_str()
        .is_some_and(|c| c.starts_with("You name chat conversations"));
    if naming {
        if last.contains("NONAME") {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error":{"message":"no names today"}})),
            )
                .into_response();
        }
        let mut chunks = vec![delta("\"Billing test fix.\"")];
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        return event_stream(sse(chunks));
    }
    let picking = v["messages"][0]["content"]
        .as_str()
        .filter(|c| c.starts_with("Pick the "));
    if let Some(ask) = picking {
        let answer = if ask.starts_with("Pick the group") {
            "shopping"
        } else {
            "creditcard"
        };
        let mut chunks = vec![delta(answer)];
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        return event_stream(sse(chunks));
    }
    if last.contains("FAIL500") {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":{"message":"model exploded"}})),
        )
            .into_response();
    }
    if last.contains("JSONMODE") {
        return axum::Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"Plain JSON."},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":2}})).into_response();
    }
    let user_text = last
        .rsplit_once("</plan>")
        .map_or(last.as_str(), |(_, tail)| tail);
    if user_text.contains("HOLD") {
        let started = st.hold_started.clone();
        let release = st.hold_release.clone();
        let s = stream::unfold(0u8, move |phase| {
            let started = started.clone();
            let release = release.clone();
            async move {
                match phase {
                    0 => {
                        started.notify_one();
                        Some((
                            Ok::<_, Infallible>(Bytes::from(format!(
                                "data: {}\n\n",
                                delta("Hold")
                            ))),
                            1,
                        ))
                    }
                    1 => {
                        release.notified().await;
                        Some((
                            Ok::<_, Infallible>(Bytes::from(format!(
                                "data: {}\n\n",
                                delta(" reply.")
                            ))),
                            2,
                        ))
                    }
                    2 => Some((
                        Ok::<_, Infallible>(Bytes::from(format!(
                            "data: {}\n\n",
                            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
                        ))),
                        3,
                    )),
                    3 => Some((Ok::<_, Infallible>(Bytes::from("data: [DONE]\n\n")), 4)),
                    _ => None,
                }
            }
        });
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    if let Some((_, rest)) = user_text.rsplit_once("ECHO:") {
        let tag = rest.split_whitespace().next().unwrap_or("");
        let mut chunks = vec![delta(&format!("Echoed {tag}."))];
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        return event_stream(sse(chunks));
    }
    if user_text.contains("SLOW") {
        let s = stream::unfold(0u32, |i| async move {
            if i >= 300 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            Some((
                Ok::<_, Infallible>(Bytes::from(format!("data: {}\n\n", delta("x")))),
                i + 1,
            ))
        });
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    let mut chunks = vec![delta("Hello"), delta(" there"), delta(".")];
    chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    if !last.contains("NOUSAGE") {
        chunks.push(json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":3,"total_tokens":45}}));
    }
    event_stream(sse(chunks))
}

async fn start_mock() -> Mock {
    let state = MockState::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mock {
        base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        state,
    }
}

// ---------- daemon harness ----------

struct Daemon {
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        Daemon::start_with(Paths::under(root)).await
    }
    async fn start_with(paths: Paths) -> Daemon {
        Self::start_with_remote(paths, None).await
    }
    async fn start_with_remote(paths: Paths, remote: Option<RemoteListener>) -> Daemon {
        no_real_exeat();
        let (tx, rx) = oneshot::channel::<()>();
        let sock = paths.socket.clone();
        let opts = ServeOptions { paths, home: None };
        let handle = tokio::spawn(serve_with(opts, remote, async move {
            let _ = rx.await;
        }));
        // Wait up to 60 s for the socket (a loaded CI runner can stall file I/O for many
        // seconds), and stop waiting at once if the daemon task has already ended.
        for _ in 0..2400 {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sock.exists(), "planloopd did not start");
        Daemon {
            socket: sock,
            stop: Some(tx),
            handle,
        }
    }
    fn client(&self) -> Client {
        Client::new(self.socket.clone())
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

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

fn write_config(root: &Path, mock: &Mock, default: &str, fallback: &[&str]) {
    let fb: Vec<String> = fallback.iter().map(|s| s.to_string()).collect();
    let text = format!(
        "schema: 1\nmodels:\n  default: {default}\n  aliases:\n    local/coder: {{ base_url: \"{}\", model: \"mock-coder\" }}\n    local/dead: {{ base_url: \"http://127.0.0.1:9/v1\", model: \"nobody\" }}\n    frontier/default: {{ base_url: \"https://api.anthropic.com\", model: \"some-model\", secret: anthropic }}\n  fallback: [{}]\nconversations:\n  auto_title: false\n",
        mock.base_url,
        fb.join(", ")
    );
    std::fs::write(root.join("config.yaml"), text).unwrap();
}

/// Every trace under the root must pass the contract replay validator.
fn assert_all_traces_valid(root: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(root.join("sessions")).unwrap().flatten() {
        let t = e.path().join("trace.jsonl");
        if t.exists() {
            let text = std::fs::read_to_string(&t).unwrap();
            let v = validate_trace_replay(&text);
            assert!(v.is_empty(), "{} invalid: {v:?}\n{text}", t.display());
            n += 1;
        }
    }
    n
}

fn trace_events(root: &Path, conv: &str) -> Vec<Value> {
    std::fs::read_to_string(root.join("sessions").join(conv).join("trace.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn types(evs: &[Value]) -> Vec<String> {
    evs.iter()
        .map(|e| e["type"].as_str().unwrap().to_string())
        .collect()
}

async fn setup() -> (tempfile::TempDir, Mock, Daemon) {
    let dir = tempfile::tempdir().unwrap();
    let mock = start_mock().await;
    write_config(dir.path(), &mock, "local/coder", &[]);
    let d = Daemon::start(dir.path()).await;
    (dir, mock, d)
}

// ---------- tests ----------

async fn network_daemon(root: &Path) -> (Daemon, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let remote = RemoteListener {
        listener,
        public_url: Some(base.clone()),
        tailscale: planloopd::tailscale::Tailscale {
            cli: Some(root.join("no-tailscale")),
        },
    };
    (
        Daemon::start_with_remote(Paths::under(root), Some(remote)).await,
        base,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_device_updates_shared_profile_and_name_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (daemon, base) = network_daemon(dir.path()).await;
    let socket = daemon.client();
    let local = socket.call("GET", "/v1/profile", None).unwrap();
    assert_eq!(local["device"], json!({"id":null,"name":null,"admin":true}));

    let pairing = socket.call("POST", "/v1/devices/pairing", None).unwrap();
    let http = reqwest::Client::new();
    let paired = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code":pairing["code"],"name":"Phone"}))
        .send()
        .await
        .unwrap();
    assert_eq!(paired.status(), 201);
    let paired: Value = paired.json().await.unwrap();
    let token = paired["token"].as_str().unwrap();
    let url = format!("{base}/v1/profile");
    for request in [
        http.get(&url),
        http.put(&url).json(&json!({"display_name":"Unpaired"})),
    ] {
        assert_eq!(request.send().await.unwrap().status(), 401);
    }

    let get = |url: &str| http.get(url).bearer_auth(token);
    let put = |url: &str, name: Value| {
        http.put(url)
            .bearer_auth(token)
            .json(&json!({"display_name":name}))
    };
    let mut expected = json!({
        "user":{"id":"usr_owner","display_name":null,"avatar":{"initials":null,"image_url":null}},
        "device":{"id":paired["device"]["id"],"name":"Phone","admin":false},"switchable":false
    });
    let first = get(&url).send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(first.json::<Value>().await.unwrap(), expected);
    let mut events = socket.events("").unwrap();
    let update = put(&url, json!("  Todd  ")).send().await.unwrap();
    expected["user"]["display_name"] = json!("Todd");
    assert_eq!(update.status(), 200);
    assert_eq!(update.json::<Value>().await.unwrap(), expected);
    let event = tokio::time::timeout(
        Duration::from_secs(5),
        blocking(move || events.next().unwrap().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(
        event,
        json!({"type":"profile","profile":{"user":expected["user"],"switchable":false}})
    );
    assert_eq!(
        get(&url)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        expected
    );

    daemon.stop().await;
    let (daemon, base) = network_daemon(dir.path()).await;
    let url = format!("{base}/v1/profile");
    assert_eq!(
        get(&url)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        expected
    );
    let long = put(&url, json!("x".repeat(65))).send().await.unwrap();
    assert_eq!(long.status(), 400);
    assert_eq!(
        long.json::<Value>().await.unwrap(),
        json!({"error":"Choose a name up to 64 characters."})
    );
    let socket = daemon.client();
    let stored = socket.call("GET", "/v1/profile", None).unwrap();
    assert_eq!(stored["user"], expected["user"]);

    let cleared = put(&url, Value::Null).send().await.unwrap();
    assert_eq!(cleared.status(), 200);
    expected["user"]["display_name"] = Value::Null;
    assert_eq!(cleared.json::<Value>().await.unwrap(), expected);
    let renamed = socket
        .call("PUT", "/v1/profile", Some(&json!({"display_name":"Sam"})))
        .unwrap();
    assert_eq!(renamed["device"], local["device"]);
    assert_eq!(renamed["user"]["display_name"], "Sam");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kip_doctor_report_reaches_paired_devices_and_they_can_ask_for_offered_fixes() {
    let dir = tempfile::tempdir().unwrap();
    let (daemon, base) = network_daemon(dir.path()).await;
    let socket = daemon.client();
    let empty = socket.call("GET", "/v1/doctor", None).unwrap();
    assert_eq!(empty["report"], Value::Null);

    let pairing = socket.call("POST", "/v1/devices/pairing", None).unwrap();
    let http = reqwest::Client::new();
    let paired: Value = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code":pairing["code"],"name":"Phone"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = paired["token"].as_str().unwrap().to_string();
    let report = json!({"checks": [
        {"id": "memory", "title": "Memory", "status": "problem", "summary": "Isn't running",
         "fix": {"action": "restart_services", "label": "Restart", "remote": true}}
    ], "checked_at": "2026-12-22T19:00:00Z"});

    // A phone can't send the Mac's report.
    let refused = http
        .put(format!("{base}/v1/doctor"))
        .bearer_auth(&token)
        .json(&json!({"report": report}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);

    // Kip on the Mac sends it over the socket; the phone reads it and asks for the fix.
    socket
        .call("PUT", "/v1/doctor", Some(&json!({"report": report})))
        .unwrap();
    let seen: Value = http
        .get(format!("{base}/v1/doctor"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(seen["report"]["checks"][0]["title"], "Memory");
    let asked = http
        .post(format!("{base}/v1/doctor/fixes"))
        .bearer_auth(&token)
        .json(&json!({"fix": "restart_services"}))
        .send()
        .await
        .unwrap();
    assert_eq!(asked.status(), 200);
    let asked: Value = asked.json().await.unwrap();
    let not_offered = http
        .post(format!("{base}/v1/doctor/fixes"))
        .bearer_auth(&token)
        .json(&json!({"fix": "build_workspace"}))
        .send()
        .await
        .unwrap();
    assert_eq!(not_offered.status(), 409);

    // The Mac sees the request waiting, runs it, and says so with its next report.
    let waiting = socket.call("GET", "/v1/doctor", None).unwrap();
    assert_eq!(waiting["pending"][0]["id"], asked["id"]);
    let after = socket
        .call(
            "PUT",
            "/v1/doctor",
            Some(&json!({"report": report, "handled": [asked["id"]]})),
        )
        .unwrap();
    assert_eq!(after["pending"], json!([]));
    let health = socket.call("GET", "/v1/health", None).unwrap();
    assert!(health["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("doctor")));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_roundtrip_writes_valid_trace_plan_summary_and_index() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();

    // permissions from the contract
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(root.join(".run")), 0o700);
    assert_eq!(mode(root.join(".run/planloop.sock")), 0o600);

    let c = d.client();
    let health = blocking(move || c.call("GET", "/v1/health", None))
        .await
        .unwrap();
    assert_eq!(health["name"], "planloop");
    assert_eq!(health["api_version"], 1);
    assert_eq!(health["config"]["default_alias"], "local/coder");

    let c = d.client();
    let (r, tokens) = blocking(move || {
        let mut toks = Vec::new();
        let r = c
            .chat(None, None, "Fix the failing billing test", |t| {
                toks.push(t.to_string())
            })
            .unwrap();
        (r, toks)
    })
    .await;
    assert_eq!(
        tokens,
        vec!["Hello", " there", "."],
        "streamed token by token"
    );
    assert_eq!(r.state, "success");
    assert_eq!(r.content, "Hello there.");

    // trace
    let evs = trace_events(&root, &r.conv);
    assert_eq!(
        types(&evs),
        [
            "run.start",
            "message",
            "file.change",
            "model.request",
            "model.response",
            "message",
            "file.change",
            "run.end"
        ]
    );
    assert_eq!(evs[4]["input_tokens"], 42);
    assert_eq!(evs[5]["content"], "Hello there.");
    assert_eq!(evs[7]["status"], "success");
    assert_eq!(assert_all_traces_valid(&root), 1);

    // plan
    let plan_text = std::fs::read_to_string(root.join(&r.plan)).unwrap();
    assert!(
        r.plan.starts_with("plans/") && r.plan.ends_with("-fix-the-failing-billing-test.md"),
        "{}",
        r.plan
    );
    assert!(
        validate_front_matter(FrontMatterKind::Plan, &plan_text).is_empty(),
        "{plan_text}"
    );
    assert!(
        plan_text.contains("- [x] Fix the failing billing test <!-- step:s1 -->"),
        "{plan_text}"
    );
    assert!(plan_text.contains("status: done"), "{plan_text}");
    assert!(!std::fs::read_dir(root.join("plans")).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));

    // summary
    let summary =
        std::fs::read_to_string(root.join("sessions").join(&r.conv).join("summary.md")).unwrap();
    assert!(
        validate_front_matter(FrontMatterKind::SessionSummary, &summary).is_empty(),
        "{summary}"
    );

    // the model saw the plan and no credentials
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert!(!reqs[0].0, "no Authorization header is ever sent");
    assert_eq!(reqs[0].1["model"], "mock-coder");
    assert_eq!(reqs[0].1["stream"], true);
    // The system prompt names the plan file; the plan's text comes in a message just before the
    // request, so the system prompt never changes when the plan does.
    let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap();
    assert!(
        sys.contains(&r.plan) && !sys.contains("Fix the failing billing test"),
        "{sys}"
    );
    let plan_msg = reqs[0].1["messages"][1]["content"].as_str().unwrap();
    assert!(
        plan_msg.starts_with("[planloop] The plan file")
            && plan_msg.contains("- [ ] Fix the failing billing test <!-- step:s1 -->"),
        "{plan_msg}"
    );
    // The plan is in front of the request, inside the same user message.
    assert!(
        plan_msg.ends_with("\n\nFix the failing billing test"),
        "{plan_msg}"
    );
    assert_eq!(reqs[0].1["messages"].as_array().unwrap().len(), 2);

    // run and conversation views
    let c = d.client();
    let run_id = r.run.clone();
    let run = blocking(move || c.call("GET", &format!("/v1/runs/{run_id}"), None))
        .await
        .unwrap();
    assert_eq!(run["state"], "success");
    let c = d.client();
    let convs = blocking(move || c.call("GET", "/v1/conversations", None))
        .await
        .unwrap();
    assert_eq!(convs["conversations"][0]["id"], json!(r.conv));
    assert_eq!(
        convs["conversations"][0]["title"],
        "Fix the failing billing test"
    );
    assert_eq!(convs["conversations"][0]["runs"], 1);
    d.stop().await;
    assert!(
        !root.join(".run/planloop.sock").exists(),
        "socket removed on shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_message_sees_history_and_human_plan_edits() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let r1 = blocking(move || c.chat(None, None, "Plan the release", |_| {}).unwrap()).await;

    // A person edits the plan between runs (as in Hashmark).
    let plan_path = root.join(&r1.plan);
    let edited =
        std::fs::read_to_string(&plan_path).unwrap() + "- [ ] Also check the tax rounding\n";
    std::fs::write(&plan_path, edited).unwrap();

    let c = d.client();
    let conv = r1.conv.clone();
    let r2 = blocking(move || c.chat(Some(&conv), None, "What next?", |_| {}).unwrap()).await;
    assert_eq!(r2.state, "success");
    assert_eq!(r2.plan, r1.plan, "one plan per conversation");

    let msgs = mock.last_messages();
    assert!(
        msgs[3]["content"]
            .as_str()
            .unwrap()
            .contains("Also check the tax rounding"),
        "plan re-read before the model call"
    );
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(msgs[1]["content"], "Plan the release");
    assert_eq!(msgs[2]["content"], "Hello there.");
    let last = msgs[3]["content"].as_str().unwrap();
    assert!(
        last.starts_with("[planloop] The plan file") && last.ends_with("\n\nWhat next?"),
        "{last}"
    );
    // Same system prompt as the first run: the edit did not change it.
    assert_eq!(msgs[0], mock.requests()[0].1["messages"][0]);

    let plan = std::fs::read_to_string(&plan_path).unwrap();
    assert!(
        plan.contains("- [x] Plan the release <!-- step:s1 -->"),
        "{plan}"
    );
    assert!(plan.contains("- [ ] Also check the tax rounding"), "{plan}");
    assert!(plan.contains("- [x] What next? <!-- step:s2 -->"), "{plan}");
    let order = (
        plan.find("step:s1").unwrap(),
        plan.find("tax rounding").unwrap(),
        plan.find("step:s2").unwrap(),
    );
    assert!(order.0 < order.1 && order.1 < order.2, "{plan}");
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frontier_and_unknown_aliases_are_refused_and_missing_config_explains_itself() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    let c = d.client();
    let cv = conv.clone();
    let (status, body) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content":"hi","alias":"frontier/default"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 400);
    let err = body["error"].as_str().unwrap();
    assert!(
        err.contains("E1") && err.contains("never holds keys"),
        "{err}"
    );

    let c = d.client();
    let cv = conv.clone();
    let (status, body) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content":"hi","alias":"local/nope"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 400);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("unknown model alias"));

    // frontier as the default is refused too
    write_config(&root, &mock, "frontier/default", &[]);
    let c = d.client();
    let cv = conv.clone();
    let e = blocking(move || c.chat(Some(&cv), None, "hi", |_| {}).unwrap_err()).await;
    assert!(e.contains("E1"), "{e}");

    std::fs::remove_file(root.join("config.yaml")).unwrap();
    let c = d.client();
    let cv = conv.clone();
    let e = blocking(move || c.chat(Some(&cv), None, "hi", |_| {}).unwrap_err()).await;
    assert!(e.contains("planloop init"), "{e}");

    assert!(
        !root
            .join("sessions")
            .join(&conv)
            .join("trace.jsonl")
            .exists(),
        "refused messages write nothing"
    );
    assert!(mock.requests().is_empty(), "no model call was made");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_mid_stream_and_busy_conversation_queues_followup() {
    let (dir, _mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Subscribe to the conversation's events before the message is posted. The daemon emits
    // its `run` event only after the plan file is written and the run is registered. Waiting
    // for the first streamed token also means the cancel below lands mid-stream.
    let c = d.client();
    let cv = conv.clone();
    let (subscribed_tx, subscribed_rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        let events = c.events(&format!("conv={cv}")).unwrap();
        subscribed_tx.send(()).unwrap();
        for ev in events {
            let ev = ev.unwrap();
            // The first streamed token: the run is registered and mid-stream.
            if ev["type"] == "message" && ev["delta"].is_string() {
                return ev["run"].as_str().unwrap().to_string();
            }
        }
        panic!("event stream closed before the run started");
    });
    subscribed_rx.recv().unwrap();

    let c = d.client();
    let cv = conv.clone();
    let chat = tokio::task::spawn_blocking(move || {
        let mut n = 0;
        let r = c.chat(Some(&cv), None, "SLOW please", |_| n += 1).unwrap();
        (r, n)
    });
    let run_id = blocking(move || watcher.join().unwrap()).await;

    // Posting while a run is active now queues the message and returns 202.
    let c = d.client();
    let cv = conv.clone();
    let (status, body) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content":"ECHO:aftercancel"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(status, 202, "{body}");
    let queued_run = body["run"].as_str().unwrap().to_string();
    assert_eq!(body["queued"], true, "{body}");
    assert_eq!(body["position"], 1, "{body}");

    let c = d.client();
    let rid = run_id.clone();
    blocking(move || {
        c.call("POST", &format!("/v1/runs/{rid}/cancel"), None)
            .unwrap()
    })
    .await;
    let (r, n) = chat.await.unwrap();
    assert_eq!(r.state, "cancelled");
    assert!(n > 0, "some tokens streamed before the cancel");

    let c = d.client();
    let rid = run_id.clone();
    let (status, _) = blocking(move || {
        c.request("POST", &format!("/v1/runs/{rid}/cancel"), None)
            .unwrap()
    })
    .await;
    assert_eq!(status, 409, "second cancel");

    // Once the active run exits as cancelled, the queued follow-up automatically runs.
    let finished = wait_run(&d, &queued_run).await;
    assert_eq!(finished["state"], "success", "{finished}");

    let evs = trace_events(&root, &conv);
    let ends: Vec<(&str, &str)> = evs
        .iter()
        .filter(|e| e["type"] == "run.end")
        .map(|e| (e["run"].as_str().unwrap(), e["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ends,
        vec![
            (run_id.as_str(), "cancelled"),
            (queued_run.as_str(), "success"),
        ]
    );
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

async fn wait_run(d: &Daemon, run: &str) -> Value {
    let c = d.client();
    let rid = run.to_string();
    blocking(move || {
        for _ in 0..400 {
            let r = c.call("GET", &format!("/v1/runs/{rid}"), None).unwrap();
            let st = r["state"].as_str().unwrap_or("");
            if st != "running" && st != "queued" && st != "cancelling" {
                return r;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("run {rid} did not finish");
    })
    .await
}

fn upload_attachment(
    socket: &Path,
    conv: &str,
    name: &str,
    ctype: &str,
    body: &[u8],
) -> (u16, Value) {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let head = format!(
        "POST /v1/conversations/{conv}/attachments?name={name} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    let _ = s.write_all(body);
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_slice(&out[split + 4..]).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_followup_runs_with_first_reply_in_context_and_is_visible_in_messages() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Subscribe to SSE before posting so we observe every run transition in order.
    let c = d.client();
    let cv = conv.clone();
    let (sub_tx, sub_rx) = std::sync::mpsc::channel();
    let sse_collector = std::thread::spawn(move || {
        let events = c.events(&format!("conv={cv}")).unwrap();
        sub_tx.send(()).unwrap();
        let mut transitions = Vec::new();
        for ev in events {
            let ev = ev.unwrap();
            if ev["type"] == "run" {
                let id = ev["run"]["id"].as_str().unwrap().to_string();
                let st = ev["run"]["state"].as_str().unwrap().to_string();
                transitions.push((id, st.clone()));
                if transitions.iter().filter(|(_, s)| s == "success").count() == 2 {
                    break;
                }
            }
        }
        transitions
    });
    sub_rx.recv().unwrap();

    // Start the first run and hold it mid-stream.
    let c = d.client();
    let cv = conv.clone();
    let (st1, body1) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "HOLD turn 1"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(st1, 202, "{body1}");
    assert_eq!(body1["queued"], false, "{body1}");
    let run1 = body1["run"].as_str().unwrap().to_string();
    mock.wait_hold().await;

    // Send a follow-up while run1 is active.
    let c = d.client();
    let cv = conv.clone();
    let (st2, body2) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "ECHO:second"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(st2, 202, "{body2}");
    assert_eq!(body2["queued"], true, "{body2}");
    assert_eq!(body2["position"], 1, "{body2}");
    let run2 = body2["run"].as_str().unwrap().to_string();

    // While waiting: GET /v1/runs/{run2} reports queued, GET .../messages lists it under queued
    // without touching the linear trace, and GET /v1/conversations shows queued_count.
    let c = d.client();
    let r2 = run2.clone();
    let run2_info = blocking(move || c.call("GET", &format!("/v1/runs/{r2}"), None).unwrap()).await;
    assert_eq!(run2_info["state"], "queued", "{run2_info}");

    let c = d.client();
    let cv = conv.clone();
    let history_while = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    assert_eq!(history_while["active_run"], json!(run1), "{history_while}");
    let msgs_while = history_while["messages"].as_array().unwrap();
    assert_eq!(
        msgs_while.len(),
        1,
        "only turn 1 is in trace so far: {history_while}"
    );
    let queued = history_while["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1, "{history_while}");
    assert_eq!(queued[0]["run"], json!(run2));
    assert_eq!(queued[0]["role"], "user");
    assert_eq!(queued[0]["content"], "ECHO:second");
    assert!(queued[0]["ts"].is_string());

    let conv_row = list(&d)
        .into_iter()
        .find(|v| v["id"] == json!(conv))
        .unwrap();
    assert_eq!(conv_row["active_run"], json!(run1));
    assert_eq!(conv_row["queued_count"], 1);

    // Release turn 1; turn 2 starts automatically and completes.
    mock.release_hold();
    let r1_done = wait_run(&d, &run1).await;
    let r2_done = wait_run(&d, &run2).await;
    assert_eq!(r1_done["state"], "success", "{r1_done}");
    assert_eq!(r2_done["state"], "success", "{r2_done}");

    // Turn 2 saw turn 1's reply in its model context.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let turn2_msgs = reqs[1].1["messages"].as_array().unwrap();
    assert!(
        turn2_msgs
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "Hold reply."),
        "turn 2 context missing turn 1 reply: {turn2_msgs:?}"
    );

    // After both finish, queued is gone and messages has all 4 rows in order.
    let c = d.client();
    let cv = conv.clone();
    let history_after = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    assert!(history_after.get("queued").is_none(), "{history_after}");
    assert!(history_after.get("active_run").is_none(), "{history_after}");
    let msgs = history_after["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4, "{history_after}");
    assert_eq!(msgs[0]["content"], "HOLD turn 1");
    assert_eq!(msgs[1]["content"], "Hold reply.");
    assert_eq!(msgs[2]["content"], "ECHO:second");
    assert_eq!(msgs[3]["content"], "Echoed second.");

    // SSE observed run1 running -> run2 queued -> run1 success -> run2 running -> run2 success.
    let transitions = blocking(move || sse_collector.join().unwrap()).await;
    assert_eq!(
        transitions,
        vec![
            (run1.clone(), "running".into()),
            (run2.clone(), "queued".into()),
            (run1.clone(), "success".into()),
            (run2.clone(), "running".into()),
            (run2.clone(), "success".into()),
        ]
    );
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_queued_followups_execute_in_fifo_order() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    let c = d.client();
    let cv = conv.clone();
    let run1 = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "HOLD first"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await;
    mock.wait_hold().await;

    let mut queued_runs = Vec::new();
    for (i, tag) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let c = d.client();
        let cv = conv.clone();
        let content = format!("ECHO:{tag}");
        let (status, body) = blocking(move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": content})),
            )
            .unwrap()
        })
        .await;
        assert_eq!(status, 202, "{body}");
        assert_eq!(body["queued"], true, "{body}");
        assert_eq!(body["position"], i + 1, "{body}");
        queued_runs.push(body["run"].as_str().unwrap().to_string());
    }

    let c = d.client();
    let cv = conv.clone();
    let history = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    let q_ids: Vec<&str> = history["queued"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["run"].as_str().unwrap())
        .collect();
    assert_eq!(
        q_ids,
        queued_runs.iter().map(String::as_str).collect::<Vec<_>>()
    );

    mock.release_hold();
    let last_done = wait_run(&d, queued_runs.last().unwrap()).await;
    assert_eq!(last_done["state"], "success", "{last_done}");

    // Trace is strictly sequential: each run starts and finishes in FIFO order.
    let evs = trace_events(&root, &conv);
    let lifecycle: Vec<(&str, &str)> = evs
        .iter()
        .filter(|e| e["type"] == "run.start" || e["type"] == "run.end")
        .map(|e| (e["type"].as_str().unwrap(), e["run"].as_str().unwrap()))
        .collect();
    let expected = vec![
        ("run.start", run1.as_str()),
        ("run.end", run1.as_str()),
        ("run.start", queued_runs[0].as_str()),
        ("run.end", queued_runs[0].as_str()),
        ("run.start", queued_runs[1].as_str()),
        ("run.end", queued_runs[1].as_str()),
        ("run.start", queued_runs[2].as_str()),
        ("run.end", queued_runs[2].as_str()),
    ];
    assert_eq!(lifecycle, expected);

    let c = d.client();
    let cv = conv.clone();
    let history_after = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    assert!(history_after.get("queued").is_none(), "{history_after}");
    let contents: Vec<&str> = history_after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            "HOLD first",
            "Hold reply.",
            "ECHO:alpha",
            "Echoed alpha.",
            "ECHO:beta",
            "Echoed beta.",
            "ECHO:gamma",
            "Echoed gamma.",
        ]
    );
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_queued_run_skips_it_without_disturbing_active_run() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    let c = d.client();
    let cv = conv.clone();
    let (sub_tx, sub_rx) = std::sync::mpsc::channel();
    let cancel_watcher = std::thread::spawn(move || {
        let events = c.events(&format!("conv={cv}")).unwrap();
        sub_tx.send(()).unwrap();
        for ev in events {
            let ev = ev.unwrap();
            if ev["type"] == "run" && ev["run"]["state"] == "cancelled" {
                return ev["run"]["id"].as_str().unwrap().to_string();
            }
        }
        panic!("event stream closed before cancelled event");
    });
    sub_rx.recv().unwrap();

    let c = d.client();
    let cv = conv.clone();
    let run1 = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "HOLD active"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await;
    mock.wait_hold().await;

    let c = d.client();
    let cv = conv.clone();
    let run2 = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "ECHO:cancelme"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await;

    let c = d.client();
    let cv = conv.clone();
    let run3 = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "ECHO:keepme"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await;

    // Cancel the first queued run while run1 is still active.
    let c = d.client();
    let r2 = run2.clone();
    let cancelled = blocking(move || {
        c.call("POST", &format!("/v1/runs/{r2}/cancel"), None)
            .unwrap()
    })
    .await;
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    assert!(cancelled["ended"].is_string(), "{cancelled}");

    let sse_cancelled_id = blocking(move || cancel_watcher.join().unwrap()).await;
    assert_eq!(sse_cancelled_id, run2);

    // Cancelling it again returns 409.
    let c = d.client();
    let r2 = run2.clone();
    let (again_st, _) = blocking(move || {
        c.request("POST", &format!("/v1/runs/{r2}/cancel"), None)
            .unwrap()
    })
    .await;
    assert_eq!(again_st, 409);

    // Active run is untouched and queued now only lists run3.
    let c = d.client();
    let cv = conv.clone();
    let history = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    assert_eq!(history["active_run"], json!(run1));
    let queued = history["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1, "{history}");
    assert_eq!(queued[0]["run"], json!(run3));

    // Release active run; run1 and run3 finish, run2 never executes.
    mock.release_hold();
    let r1_done = wait_run(&d, &run1).await;
    let r3_done = wait_run(&d, &run3).await;
    assert_eq!(r1_done["state"], "success", "{r1_done}");
    assert_eq!(r3_done["state"], "success", "{r3_done}");

    assert_eq!(
        mock.requests().len(),
        2,
        "cancelled queued run never called model"
    );
    let evs = trace_events(&root, &conv);
    assert!(
        !evs.iter().any(|e| e["run"] == json!(run2)),
        "cancelled queued run never touched trace"
    );
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_preserves_attachments_and_validates_upfront() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    let c = d.client();
    let cv = conv.clone();
    let run1 = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "HOLD first"})),
        )
        .unwrap()["run"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await;
    mock.wait_hold().await;

    // Invalid requests fail immediately even while a run is active.
    let c = d.client();
    let cv = conv.clone();
    let (empty_st, _) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "   "})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(empty_st, 400);

    // Upload an attachment and queue a message carrying it.
    let sock = d.socket.clone();
    let cv = conv.clone();
    let (up_st, att) = blocking(move || {
        upload_attachment(
            &sock,
            &cv,
            "notes.txt",
            "text/plain",
            b"queued attachment payload",
        )
    })
    .await;
    assert_eq!(up_st, 201, "{att}");
    let att_id = att["id"].as_str().unwrap().to_string();

    let c = d.client();
    let cv = conv.clone();
    let aid = att_id.clone();
    let (q_st, q_body) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "ECHO:withatt", "attachments": [aid]})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(q_st, 202, "{q_body}");
    assert_eq!(q_body["queued"], true, "{q_body}");
    let run2 = q_body["run"].as_str().unwrap().to_string();

    // Reusing the same attachment while the first message is still queued fails immediately with 409.
    let c = d.client();
    let cv = conv.clone();
    let aid = att_id.clone();
    let (dup_st, _) = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "dup", "attachments": [aid]})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(dup_st, 409);

    // Attachment metadata is visible in GET .../messages while queued.
    let c = d.client();
    let cv = conv.clone();
    let history_while = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    let q_atts = history_while["queued"][0]["attachments"]
        .as_array()
        .unwrap();
    assert_eq!(q_atts.len(), 1, "{history_while}");
    assert_eq!(q_atts[0]["id"], json!(att_id));
    assert_eq!(q_atts[0]["name"], "notes.txt");

    // Release active run; run2 receives the attachment payload in its model request.
    mock.release_hold();
    let r1_done = wait_run(&d, &run1).await;
    let r2_done = wait_run(&d, &run2).await;
    assert_eq!(r1_done["state"], "success", "{r1_done}");
    assert_eq!(r2_done["state"], "success", "{r2_done}");

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let last_user_content = reqs[1].1["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        last_user_content.contains("queued attachment payload"),
        "attachment content missing from model request: {last_user_content}"
    );

    // After run2 starts and finishes, the attachment appears on run2's trace message.
    let c = d.client();
    let cv = conv.clone();
    let history_after = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    assert!(history_after.get("queued").is_none(), "{history_after}");
    let run2_msg = history_after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["run"] == json!(run2) && m["role"] == "user")
        .unwrap();
    assert_eq!(run2_msg["attachments"][0]["id"], json!(att_id));
    assert_eq!(assert_all_traces_valid(&root), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_conversation_cancels_queued_messages() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    let c = d.client();
    let cv = conv.clone();
    blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "HOLD deleting"})),
        )
        .unwrap()
    })
    .await;
    mock.wait_hold().await;

    let c = d.client();
    let cv = conv.clone();
    let queued = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "ECHO:never"})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(queued["queued"], true, "{queued}");
    let queued_run = queued["run"].as_str().unwrap().to_string();

    let c = d.client();
    let cv = conv.clone();
    let deleted = blocking(move || {
        c.call("DELETE", &format!("/v1/conversations/{cv}"), None)
            .unwrap()
    })
    .await;
    assert_eq!(deleted["deleted"], true);

    // Queued message never ran, and the conversation & run are gone.
    assert_eq!(mock.requests().len(), 1);
    assert!(!root.join("sessions").join(&conv).exists());
    let c = d.client();
    let (st, _) = blocking(move || {
        c.request("GET", &format!("/v1/runs/{queued_run}"), None)
            .unwrap()
    })
    .await;
    assert_eq!(st, 404);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_errors_and_fallback() {
    let (dir, mock, d) = setup().await;
    let root = dir.path().to_path_buf();

    let c = d.client();
    let r = blocking(move || c.chat(None, None, "FAIL500", |_| {}).unwrap()).await;
    assert_eq!(r.state, "error");
    assert!(r.error.as_deref().unwrap().contains("500"), "{:?}", r.error);
    let evs = trace_events(&root, &r.conv);
    assert_eq!(evs.last().unwrap()["status"], "error");
    assert!(evs.iter().any(
        |e| e["role"] == "system" && e["content"].as_str().unwrap().contains("model exploded")
    ));

    // default alias is down; the local fallback answers
    write_config(&root, &mock, "local/dead", &["local/coder"]);
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hello", |_| {}).unwrap()).await;
    assert_eq!(r.state, "success", "{:?}", r.error);
    let evs = trace_events(&root, &r.conv);
    let reqs: Vec<_> = evs
        .iter()
        .filter(|e| e["type"] == "model.request")
        .map(|e| e["alias"].as_str().unwrap())
        .collect();
    assert_eq!(reqs, ["local/dead", "local/coder"]);
    assert_eq!(
        evs.iter().find(|e| e["type"] == "model.response").unwrap()["alias"],
        "local/coder"
    );

    // dead with no fallback: error, not a hang
    write_config(&root, &mock, "local/dead", &[]);
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hello", |_| {}).unwrap()).await;
    assert_eq!(r.state, "error");
    assert!(r.error.unwrap().contains("cannot reach"));
    assert_eq!(assert_all_traces_valid(&root), 3);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_quirks_strict_no_usage_and_json() {
    let (dir, mock, d) = setup().await;
    mock.state.strict.store(true, Ordering::SeqCst);
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hi", |_| {}).unwrap()).await;
    assert_eq!(r.content, "Hello there.");
    assert!(
        mock.requests()
            .last()
            .unwrap()
            .1
            .get("stream_options")
            .is_none(),
        "retried without stream_options"
    );
    mock.state.strict.store(false, Ordering::SeqCst);

    let c = d.client();
    let r = blocking(move || c.chat(None, None, "NOUSAGE", |_| {}).unwrap()).await;
    let evs = trace_events(dir.path(), &r.conv);
    assert_eq!(
        evs.iter().find(|e| e["type"] == "model.response").unwrap()["tokens_estimated"],
        true
    );

    let c = d.client();
    let r = blocking(move || c.chat(None, None, "JSONMODE", |_| {}).unwrap()).await;
    assert_eq!(r.content, "Plain JSON.");
    assert_eq!(assert_all_traces_valid(dir.path()), 3);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secrets_are_redacted_before_trace_plan_and_model() {
    let (dir, mock, d) = setup().await;
    let key = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let c = d.client();
    let r = blocking(move || {
        c.chat(
            None,
            None,
            &format!("my key is {key} please store it"),
            |_| {},
        )
        .unwrap()
    })
    .await;
    assert_eq!(r.state, "success");
    let req = serde_json::to_string(&mock.requests()).unwrap();
    assert!(
        !req.contains("ABCDEFGHIJ") && req.contains("[redacted]"),
        "{req}"
    );
    for p in [
        dir.path()
            .join("sessions")
            .join(&r.conv)
            .join("trace.jsonl"),
        dir.path().join(&r.plan),
    ] {
        assert!(
            !std::fs::read_to_string(&p).unwrap().contains("ABCDEFGHIJ"),
            "{}",
            p.display()
        );
    }
    assert_eq!(assert_all_traces_valid(dir.path()), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_errors_are_json() {
    let (_dir, _mock, d) = setup().await;
    let cases = [
        ("GET", "/nope", None, 404),
        ("DELETE", "/v1/health", None, 405),
        ("GET", "/v1/runs/run_01NOPE", None, 404),
        (
            "POST",
            "/v1/conversations/conv_01NOPE/messages",
            Some(json!({"content":"x"})),
            404,
        ),
        (
            "POST",
            "/v1/conversations/../../etc/messages",
            Some(json!({"content":"x"})),
            404,
        ),
    ];
    for (m, p, b, want) in cases {
        let c = d.client();
        let (status, body) = blocking(move || c.request(m, p, b.as_ref()).unwrap()).await;
        assert_eq!(status, want, "{m} {p}: {body}");
        assert!(body["error"].is_string(), "{m} {p}: {body}");
    }
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    for body in [
        json!({}),
        json!({"content": ""}),
        json!({"content": "x", "alias": 3}),
    ] {
        let c = d.client();
        let cv = conv.clone();
        let (status, v) = blocking(move || {
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&body),
            )
            .unwrap()
        })
        .await;
        assert_eq!(status, 400, "{v}");
        assert!(v["error"].is_string());
    }
    // raw invalid JSON
    let sock = d.socket.clone();
    let cv = conv.clone();
    let resp = blocking(move || {
        use std::io::{Read, Write};
        let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        write!(s, "POST /v1/conversations/{cv}/messages HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 5\r\n\r\n{{oops").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    })
    .await;
    assert!(
        resp.starts_with("HTTP/1.1 400") && resp.contains("invalid JSON body"),
        "{resp}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_recovers_interrupted_runs_and_rebuilds_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let mock = start_mock().await;
    write_config(&root, &mock, "local/coder", &[]);

    // A trace left behind by a crash: run.start and a message, no run.end, and a torn last line.
    let conv = "conv_01JF8QCRASHED0000000000";
    std::fs::create_dir_all(root.join("sessions").join(conv)).unwrap();
    let lines = [
        json!({"v":1,"ts":"2026-12-11T09:44:00.000-08:00","conv":conv,"run":"run_01JF8QCRASHED","seq":1,"type":"run.start","alias":"local/coder","plan":"plans/2026-12-11-crashed.md"}),
        json!({"v":1,"ts":"2026-12-11T09:44:00.100-08:00","conv":conv,"run":"run_01JF8QCRASHED","seq":2,"type":"message","role":"user","content":"hello"}),
    ];
    let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    text.push_str("{\"v\":1,\"ts\":\"2026-12-11T09:4");
    std::fs::write(root.join("sessions").join(conv).join("trace.jsonl"), text).unwrap();

    let d = Daemon::start(&root).await;
    let evs = trace_events(&root, conv);
    assert_eq!(types(&evs), ["run.start", "message", "message", "run.end"]);
    assert_eq!(evs[3]["status"], "error");
    assert!(std::fs::read_dir(root.join("sessions").join(conv))
        .unwrap()
        .any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("trace.jsonl.partial-")));
    let c = d.client();
    let run = blocking(move || c.call("GET", "/v1/runs/run_01JF8QCRASHED", None).unwrap()).await;
    assert_eq!(run["state"], "error");

    // A good run, then delete the index entirely and restart.
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hello again", |_| {}).unwrap()).await;
    d.stop().await;
    for f in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
        let _ = std::fs::remove_file(root.join(".cache").join(f));
    }
    let d = Daemon::start(&root).await;
    let c = d.client();
    let rid = r.run.clone();
    let run = blocking(move || c.call("GET", &format!("/v1/runs/{rid}"), None).unwrap()).await;
    assert_eq!(run["state"], "success");
    assert_eq!(run["input_tokens"], 42);
    let c = d.client();
    let convs = blocking(move || c.call("GET", "/v1/conversations", None).unwrap()).await;
    assert_eq!(convs["conversations"].as_array().unwrap().len(), 2);
    // the conversation continues after a restart
    let c = d.client();
    let cv = r.conv.clone();
    let r2 = blocking(move || c.chat(Some(&cv), None, "still there?", |_| {}).unwrap()).await;
    assert_eq!(r2.state, "success");
    assert_eq!(r2.plan, r.plan);
    assert_eq!(assert_all_traces_valid(&root), 2);

    // a second daemon on the same root is refused
    let e = serve(
        ServeOptions {
            paths: Paths::under(&root),
            home: None,
        },
        async {},
    )
    .await
    .unwrap_err();
    assert!(e.contains("already listening"), "{e}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_a_root_inside_dot_exeat() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".exeat/planloop");
    std::fs::create_dir_all(&root).unwrap();
    let e = serve(
        ServeOptions {
            paths: Paths::under(&root),
            home: Some(home.path().to_path_buf()),
        },
        async {},
    )
    .await
    .unwrap_err();
    assert!(e.contains("inside ~/.exeat"), "{e}");
}

// ---------- standalone layout and MCP discovery ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socket_and_index_can_live_outside_planloop_home() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let mock = start_mock().await;
    write_config(home.path(), &mock, "local/coder", &[]);
    let paths = Paths {
        home: home.path().to_path_buf(),
        socket: elsewhere.path().join("support/Planloop/planloop.sock"),
        cache_dir: elsewhere.path().join("caches/Planloop"),
    };
    let d = Daemon::start_with(paths).await;
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(elsewhere.path().join("support/Planloop")), 0o700);
    assert_eq!(
        mode(elsewhere.path().join("support/Planloop/planloop.sock")),
        0o600
    );
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hello", |_| {}).unwrap()).await;
    assert_eq!(r.state, "success");
    assert!(elsewhere
        .path()
        .join("caches/Planloop/index.sqlite")
        .exists());
    assert!(elsewhere
        .path()
        .join("support/Planloop/planloopd.pid")
        .exists());
    assert!(!home.path().join(".run").exists() && !home.path().join("index.sqlite").exists());
    assert!(home.path().join(&r.plan).exists());
    let c = d.client();
    let h = blocking(move || c.call("GET", "/v1/health", None).unwrap()).await;
    assert_eq!(
        h["index"],
        json!(elsewhere.path().join("caches/Planloop/index.sqlite"))
    );
    assert_eq!(assert_all_traces_valid(home.path()), 1);
    d.stop().await;
    assert!(!elsewhere
        .path()
        .join("support/Planloop/planloop.sock")
        .exists());
}

const FAKE_MUSTERBOOK: &str = r#"#!/bin/sh
# Minimal MCP stdio server standing in for Musterbook.
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake-musterbook","version":"0"}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"memory.search","inputSchema":{"type":"object"}},{"name":"memory.read","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
  esac
done
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_fine_without_musterbook() {
    let (dir, _mock, d) = setup().await;
    let c = d.client();
    let h = blocking(move || c.call("GET", "/v1/health", None).unwrap()).await;
    assert_eq!(h["config"]["mcp_servers"], json!([]));
    let c = d.client();
    let t = blocking(move || c.call("GET", "/v1/tools", None).unwrap()).await;
    assert_eq!(
        t,
        json!({"servers": [], "memory_server": null, "approvals": {}})
    );
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "no memory today", |_| {}).unwrap()).await;
    assert_eq!(r.state, "success");
    assert_eq!(assert_all_traces_valid(dir.path()), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finds_musterbook_through_mcp_config_only() {
    let (dir, mock, d) = setup().await;
    let script = dir.path().join("fake-musterbook.sh");
    std::fs::write(&script, FAKE_MUSTERBOOK).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_config(dir.path(), &mock, "local/coder", &[]);
    let mut cfg = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    cfg.push_str(&format!(
        "tools:\n  mcp_servers:\n    musterbook: {{ command: \"{}\", trust: host }}\n    broken: {{ command: \"/nonexistent/mcp-server\", args: [\"mcp\"], trust: host }}\n    web: {{ command: \"web-mcp\", trust: sandbox }}\n",
        script.display()
    ));
    std::fs::write(dir.path().join("config.yaml"), cfg).unwrap();

    let c = d.client();
    let h = blocking(move || c.call("GET", "/v1/health", None).unwrap()).await;
    assert_eq!(
        h["config"]["mcp_servers"],
        json!(["broken", "musterbook", "web"])
    );
    let c = d.client();
    let t = blocking(move || c.call("GET", "/v1/tools", None).unwrap()).await;
    assert_eq!(t["memory_server"], "musterbook", "{t}");
    let s = t["servers"].as_array().unwrap();
    // servers are listed sorted by name: broken, musterbook, web
    assert_eq!(s[1]["status"], "ok");
    assert_eq!(
        s[1]["tools"],
        json!(["musterbook.memory.search", "musterbook.memory.read"])
    );
    assert_eq!(s[0]["status"], "error");
    assert!(
        s[0]["error"].as_str().unwrap().contains("cannot start"),
        "{t}"
    );
    assert!(
        s[2]["status"].as_str().unwrap().starts_with("not started"),
        "{t}"
    );
    // a broken server never stops the loop
    let c = d.client();
    let r = blocking(move || c.chat(None, None, "hello", |_| {}).unwrap()).await;
    assert_eq!(r.state, "success");
    d.stop().await;
}

// ---------- the conversation list: names, order, delete ----------

fn list(d: &Daemon) -> Vec<Value> {
    d.client().call("GET", "/v1/conversations", None).unwrap()["conversations"]
        .as_array()
        .unwrap()
        .clone()
}

fn ids(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

fn auto_title_on(root: &Path) {
    let cfg = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let cfg = cfg.replace("auto_title: false", "auto_title: true");
    assert!(
        planloop_contract::validate_config_yaml(&cfg).is_empty(),
        "{cfg}"
    );
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conversations_can_be_renamed_and_kept_in_your_own_order() {
    let (dir, _mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let (a, b, cc) = blocking(move || {
        let a = c
            .chat(None, None, "Make a threejs demo with a dog", |_| {})
            .unwrap()
            .conv;
        let b = c.create_conversation().unwrap();
        let cc = c.create_conversation().unwrap();
        (a, b, cc)
    })
    .await;
    assert_eq!(
        ids(&list(&d)),
        [cc.clone(), b.clone(), a.clone()],
        "newest first"
    );

    // Watch the stream the apps watch.
    let c = d.client();
    let (subscribed_tx, subscribed_rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        let events = c.events("").unwrap();
        subscribed_tx.send(()).unwrap();
        let mut seen = Vec::new();
        for ev in events {
            let ev = ev.unwrap();
            if ev["type"] == "conversation" || ev["type"] == "conversations" {
                seen.push(ev);
                if seen.len() == 3 {
                    return seen;
                }
            }
        }
        panic!("event stream closed");
    });
    subscribed_rx.recv().unwrap();

    // Rename: the person's name wins, one line, and clearing it brings the first message back.
    let c = d.client();
    let path = format!("/v1/conversations/{a}");
    let row = blocking(move || c.call("PATCH", &path, Some(&json!({"title": "  Dog\n demo  "}))))
        .await
        .unwrap();
    assert_eq!(
        (row["title"].as_str(), row["renamed"].as_bool()),
        (Some("Dog demo"), Some(true))
    );
    let rows = list(&d);
    let ra = rows.iter().find(|r| r["id"] == json!(a)).unwrap();
    assert_eq!(ra["title"], "Dog demo");
    assert_eq!(ra["runs"], 1, "the index's stats stay");

    // Your own order, kept across a restart; ids it leaves out stay on top.
    let c = d.client();
    let order = json!({"ids": [a, cc]});
    let reordered = blocking(move || c.call("PUT", "/v1/conversations/order", Some(&order)))
        .await
        .unwrap();
    assert_eq!(
        ids(reordered["conversations"].as_array().unwrap()),
        [b.clone(), a.clone(), cc.clone()]
    );

    let c = d.client();
    let path = format!("/v1/conversations/{a}");
    let row = blocking(move || c.call("PATCH", &path, Some(&json!({"title": null}))))
        .await
        .unwrap();
    assert_eq!(row["title"], "Make a threejs demo with a dog");
    assert!(row.get("renamed").is_none());

    let seen = blocking(move || watcher.join().unwrap()).await;
    assert_eq!(seen[0]["change"], "renamed");
    assert_eq!(
        (seen[0]["conv"].as_str(), seen[0]["title"].as_str()),
        (Some(a.as_str()), Some("Dog demo"))
    );
    assert_eq!(seen[1]["change"], "reordered");
    assert_eq!(seen[1]["order"], json!([b, a, cc]));
    assert_eq!(seen[2]["change"], "renamed");
    assert_eq!(seen[2]["renamed"], false);

    // Bad requests.
    let c = d.client();
    let a2 = a.clone();
    let (s1, s2, s3, s4) = blocking(move || {
        (
            c.request(
                "PATCH",
                "/v1/conversations/conv_01NOSUCHCONV",
                Some(&json!({"title": "x"})),
            )
            .unwrap()
            .0,
            c.request(
                "PATCH",
                &format!("/v1/conversations/{a2}"),
                Some(&json!({"title": 7})),
            )
            .unwrap()
            .0,
            c.request(
                "PUT",
                "/v1/conversations/order",
                Some(&json!({"ids": ["../x"]})),
            )
            .unwrap()
            .0,
            c.request("PUT", "/v1/conversations/order", Some(&json!({})))
                .unwrap()
                .0,
        )
    })
    .await;
    assert_eq!((s1, s2, s3, s4), (404, 400, 400, 400));

    d.stop().await;
    let d = Daemon::start(&root).await;
    let c = d.client();
    let new = blocking(move || c.create_conversation().unwrap()).await;
    assert_eq!(
        ids(&list(&d)),
        [new, b, a, cc],
        "a new conversation goes on top"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_conversation_stops_its_run_and_removes_its_files() {
    let (dir, _mock, d) = setup().await;
    let root = dir.path().to_path_buf();
    let c = d.client();
    let (kept, gone) = blocking(move || {
        let kept = c.chat(None, None, "Keep this one", |_| {}).unwrap();
        let gone = c.chat(None, None, "Fix the billing test", |_| {}).unwrap();
        (kept, gone)
    })
    .await;
    assert!(root.join(&gone.plan).exists());
    // A card it showed with a picture of the page, as the preview step records it.
    let previews = root.join("previews");
    std::fs::create_dir_all(&previews).unwrap();
    std::fs::write(previews.join("pv_GONE1.png"), b"\x89PNG").unwrap();
    std::fs::write(previews.join("pv_KEPT1.png"), b"\x89PNG").unwrap();
    let card = json!({"type": "preview", "conv": gone.conv, "preview": "pv_GONE1", "image": true});
    let mut trace = std::fs::OpenOptions::new()
        .append(true)
        .open(root.join("sessions").join(&gone.conv).join("trace.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut trace, format!("{card}\n").as_bytes()).unwrap();
    drop(trace);
    let c = d.client();
    let order = json!({"ids": [gone.conv, kept.conv]});
    blocking(move || {
        c.call("PUT", "/v1/conversations/order", Some(&order))
            .unwrap()
    })
    .await;
    let c = d.client();
    let path = format!("/v1/conversations/{}", gone.conv);
    blocking(move || {
        c.call("PATCH", &path, Some(&json!({"title": "Billing"})))
            .unwrap()
    })
    .await;

    // Start slow work in it, then delete it mid-run.
    let c = d.client();
    let cv = gone.conv.clone();
    let started = blocking(move || {
        c.call(
            "POST",
            &format!("/v1/conversations/{cv}/messages"),
            Some(&json!({"content": "SLOW please"})),
        )
        .unwrap()
    })
    .await;
    let run = started["run"].as_str().unwrap().to_string();
    let c = d.client();
    let path = format!("/v1/conversations/{}", gone.conv);
    let t0 = std::time::Instant::now();
    let deleted = blocking(move || c.call("DELETE", &path, None))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "the run stopped quickly"
    );

    assert!(!root.join("sessions").join(&gone.conv).exists());
    assert!(!root.join(&gone.plan).exists(), "its plan file goes too");
    assert!(
        !previews.join("pv_GONE1.png").exists(),
        "its page pictures go too"
    );
    assert!(previews.join("pv_KEPT1.png").exists());
    assert!(
        root.join(&kept.plan).exists(),
        "other conversations keep theirs"
    );
    assert_eq!(ids(&list(&d)), std::slice::from_ref(&kept.conv));
    let order = std::fs::read_to_string(root.join("sessions/order.json")).unwrap();
    assert!(!order.contains(&gone.conv), "{order}");

    let c = d.client();
    let cv = gone.conv.clone();
    let (again, messages, post, run_status) = blocking(move || {
        (
            c.request("DELETE", &format!("/v1/conversations/{cv}"), None)
                .unwrap()
                .0,
            c.request("GET", &format!("/v1/conversations/{cv}/messages"), None)
                .unwrap()
                .0,
            c.request(
                "POST",
                &format!("/v1/conversations/{cv}/messages"),
                Some(&json!({"content": "hi"})),
            )
            .unwrap()
            .0,
            c.request("GET", &format!("/v1/runs/{run}"), None)
                .unwrap()
                .0,
        )
    })
    .await;
    assert_eq!((again, messages, post, run_status), (404, 404, 404, 404));
    assert_eq!(assert_all_traces_valid(&root), 1);

    // Nothing comes back after a restart (the index is rebuilt from what's left).
    d.stop().await;
    let d = Daemon::start(&root).await;
    assert_eq!(ids(&list(&d)), [kept.conv]);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_model_names_a_conversation_after_its_first_reply_unless_you_did() {
    let dir = tempfile::tempdir().unwrap();
    let mock = start_mock().await;
    write_config(dir.path(), &mock, "local/coder", &[]);
    auto_title_on(dir.path());
    let d = Daemon::start(dir.path()).await;

    let c = d.client();
    let (subscribed_tx, subscribed_rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        let events = c.events("").unwrap();
        subscribed_tx.send(()).unwrap();
        let mut titled = None;
        for ev in events {
            let ev = ev.unwrap();
            if ev["type"] == "conversation" && ev["change"] == "titled" {
                titled = Some(ev);
            } else if ev["type"] == "conversation" && ev["change"] == "symbol" {
                return (titled.expect("named first"), ev);
            }
        }
        panic!("event stream closed");
    });
    subscribed_rx.recv().unwrap();

    let c = d.client();
    let r = blocking(move || {
        c.chat(None, None, "Fix the failing billing test please", |_| {})
            .unwrap()
    })
    .await;
    let (ev, picked) = blocking(move || watcher.join().unwrap()).await;
    assert_eq!(
        (ev["conv"].as_str(), ev["title"].as_str()),
        (Some(r.conv.as_str()), Some("Billing test fix"))
    );
    let row = list(&d)
        .into_iter()
        .find(|v| v["id"] == json!(r.conv))
        .unwrap();
    assert_eq!(row["title"], "Billing test fix");
    assert!(row.get("renamed").is_none());

    // Right after its name it gets its picture for the list, kept with it.
    assert_eq!(picked["conv"], json!(r.conv));
    assert_eq!(picked["symbol"], "creditcard");
    assert_eq!(row["symbol"], "creditcard");

    // The naming call and the picture are small requests of their own, not part of the run's
    // trace.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 4);
    for (req, starts) in reqs[2..].iter().zip(["Pick the group", "Pick the picture"]) {
        let said = |i: usize| req.1["messages"][i]["content"].as_str().unwrap();
        assert!(said(0).starts_with(starts));
        assert!(said(1).contains("The chat is called: Billing test fix"));
        assert!(said(1).contains("Hello there."), "the answer too");
    }
    let naming = &reqs[1].1["messages"];
    assert!(naming[1]["content"]
        .as_str()
        .unwrap()
        .contains("Fix the failing billing test please"));
    assert!(naming[1]["content"]
        .as_str()
        .unwrap()
        .contains("Hello there."));
    let evs = trace_events(dir.path(), &r.conv);
    assert_eq!(
        evs.iter().filter(|e| e["type"] == "model.request").count(),
        1
    );

    // A name you give wins, and later replies never ask again.
    let c = d.client();
    let cv = r.conv.clone();
    blocking(move || {
        c.call(
            "PATCH",
            &format!("/v1/conversations/{cv}"),
            Some(&json!({"title": "Billing"})),
        )
        .unwrap();
        c.chat(Some(&cv), None, "and the next one", |_| {}).unwrap();
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock.requests().len(), 5);
    assert_eq!(list(&d)[0]["title"], "Billing");
    // Clearing your name shows the suggested one again.
    let c = d.client();
    let cv = r.conv.clone();
    let row = blocking(move || {
        c.call(
            "PATCH",
            &format!("/v1/conversations/{cv}"),
            Some(&json!({"title": ""})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(row["title"], "Billing test fix");

    // When naming fails, the start of the first message stands in, marked so that the next
    // reply asks again. The symbol is still picked.
    let c = d.client();
    let r2 = blocking(move || c.chat(None, None, "NONAME hello", |_| {}).unwrap()).await;
    let row = |id: &str| list(&d).into_iter().find(|v| v["id"] == json!(id)).unwrap();
    for _ in 0..50 {
        if row(&r2.conv).get("symbol").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(mock.requests().len(), 9);
    assert_eq!(row(&r2.conv)["title"], "NONAME hello");
    let meta: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("sessions").join(&r2.conv).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["stand_in"], 1, "{meta}");
    assert_eq!(meta["symbol"], "creditcard", "{meta}");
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
