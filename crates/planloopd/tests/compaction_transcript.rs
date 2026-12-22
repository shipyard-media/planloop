//! End-to-end integration tests for automatic rolling context compaction and
//! scoped transcript search/read (`transcript.search` / `transcript.read`) over
//! both direct HTTP tool loops and the Unix-socket MCP bridge.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::compaction::{CompactionState, SUMMARIZER_SYSTEM_OPENING};
use planloopd::config;
use planloopd::engine::{Engine, PlanView};
use planloopd::mcp_bridge::McpBridgeServer;
use planloopd::paths::Paths;
use planloopd::tools::Toolbox;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
enum Reply {
    Text(String),
    ToolCall { name: String, args: Value },
    Fail500,
    Empty,
}

#[derive(Clone, Default)]
struct MockState {
    chat_requests: Arc<Mutex<Vec<Value>>>,
    summarizer_requests: Arc<Mutex<Vec<Value>>>,
    chat_queue: Arc<Mutex<VecDeque<Reply>>>,
    summarizer_queue: Arc<Mutex<VecDeque<Reply>>>,
    default_chat: Arc<Mutex<String>>,
    default_summary: Arc<Mutex<String>>,
    fail_summarizer: Arc<AtomicBool>,
}

struct MockModel {
    base_url: String,
    state: MockState,
}

impl MockModel {
    async fn start(default_chat: &str, default_summary: &str) -> Self {
        let state = MockState {
            default_chat: Arc::new(Mutex::new(default_chat.to_string())),
            default_summary: Arc::new(Mutex::new(default_summary.to_string())),
            ..Default::default()
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            state,
        }
    }

    fn push_chat(&self, r: Reply) {
        self.state.chat_queue.lock().unwrap().push_back(r);
    }

    fn push_summary(&self, r: Reply) {
        self.state.summarizer_queue.lock().unwrap().push_back(r);
    }

    fn chat_requests(&self) -> Vec<Value> {
        self.state.chat_requests.lock().unwrap().clone()
    }

    fn summarizer_requests(&self) -> Vec<Value> {
        self.state.summarizer_requests.lock().unwrap().clone()
    }
}

fn sse_response(chunks: Vec<Value>) -> Response {
    let mut items: Vec<Result<Bytes, Infallible>> = chunks
        .into_iter()
        .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
        .collect();
    items.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(items)))
        .unwrap()
}

fn text_sse(text: &str) -> Response {
    sse_response(vec![
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ])
}

fn tool_sse(name: &str, args: &Value) -> Response {
    sse_response(vec![
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

async fn completions(State(st): State<MockState>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap();
    let sys = v["messages"][0]["content"].as_str().unwrap_or("");
    if sys.starts_with(SUMMARIZER_SYSTEM_OPENING) {
        st.summarizer_requests.lock().unwrap().push(v.clone());
        if st.fail_summarizer.load(Ordering::SeqCst) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error":{"message":"summarizer 500"}})),
            )
                .into_response();
        }
        let next = st.summarizer_queue.lock().unwrap().pop_front();
        return match next {
            Some(Reply::Fail500) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error":{"message":"summarizer 500"}})),
            )
                .into_response(),
            Some(Reply::Empty) => text_sse(""),
            Some(Reply::Text(s)) => text_sse(&s),
            Some(Reply::ToolCall { .. }) | None => {
                let s = st.default_summary.lock().unwrap().clone();
                text_sse(&s)
            }
        };
    }

    st.chat_requests.lock().unwrap().push(v.clone());
    let next = st.chat_queue.lock().unwrap().pop_front();
    match next {
        Some(Reply::ToolCall { name, args }) => tool_sse(&name, &args),
        Some(Reply::Text(s)) => text_sse(&s),
        Some(Reply::Empty) => text_sse(""),
        Some(Reply::Fail500) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":{"message":"chat 500"}})),
        )
            .into_response(),
        None => {
            let s = st.default_chat.lock().unwrap().clone();
            text_sse(&s)
        }
    }
}

struct Daemon {
    paths: Paths,
    shutdown: oneshot::Sender<()>,
    done: tokio::task::JoinHandle<()>,
}

impl Daemon {
    async fn start(root: &Path) -> Self {
        let paths = Paths::under(root);
        let (tx, rx) = oneshot::channel::<()>();
        let p = paths.clone();
        let done = tokio::spawn(async move {
            planloopd::serve(
                planloopd::ServeOptions {
                    paths: p,
                    home: None,
                },
                async {
                    let _ = rx.await;
                },
            )
            .await
            .unwrap();
        });
        let client = Client::new(&paths.socket);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if client.call("GET", "/v1/health", None).is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon never came up"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self {
            paths,
            shutdown: tx,
            done,
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.paths.socket)
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.done.await;
    }
}

async fn blocking<F: FnOnce() -> T + Send + 'static, T: Send + 'static>(f: F) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

fn write_compaction_config(
    root: &Path,
    chat_url: &str,
    summary_url: Option<&str>,
    max_active_chars: usize,
    keep_recent_turns: usize,
) {
    let small_alias = match summary_url {
        Some(u) => format!("    local/small: {{ base_url: \"{u}\", model: \"small-model\" }}\n"),
        None => String::new(),
    };
    let model_cfg = if summary_url.is_some() {
        "    model: local/small\n"
    } else {
        ""
    };
    let mut yaml = String::from("schema: 1\nmodels:\n  default: local/chat\n  aliases:\n");
    yaml.push_str(&format!(
        "    local/chat: {{ base_url: \"{chat_url}\", model: \"chat-model\" }}\n"
    ));
    yaml.push_str(&small_alias);
    yaml.push_str("conversations:\n  auto_title: false\n  compaction:\n    enabled: true\n");
    yaml.push_str(&format!(
        "    max_active_chars: {max_active_chars}\n    keep_recent_turns: {keep_recent_turns}\n    summary_max_chars: 1200\n"
    ));
    yaml.push_str(model_cfg);
    std::fs::write(root.join("config.yaml"), yaml).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn health_advertises_compaction_and_transcript_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::start("ok", "summary").await;
    write_compaction_config(dir.path(), &model.base_url, None, 48_000, 8);
    let d = Daemon::start(dir.path()).await;
    let c = d.client();
    let health = blocking(move || c.call("GET", "/v1/health", None).unwrap()).await;
    let caps: Vec<&str> = health["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(caps.contains(&"context_compaction"), "{caps:?}");
    assert!(caps.contains(&"transcript_search"), "{caps:?}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolling_and_incremental_compaction_preserve_raw_trace_and_prefer_alias() {
    let dir = tempfile::tempdir().unwrap();
    let chat_model = MockModel::start("Reply", "unused").await;
    let summ_model = MockModel::start("unused", "### Goals\nSummarized pass").await;
    write_compaction_config(
        dir.path(),
        &chat_model.base_url,
        Some(&summ_model.base_url),
        400,
        2,
    );
    let d = Daemon::start(dir.path()).await;
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Turn 1..3: exceed 220 chars across turns so turn 4 triggers pass 1 compaction.
    for i in 1..=3 {
        chat_model.push_chat(Reply::Text(format!(
            "Assistant answer #{i} {}",
            "a".repeat(60)
        )));
        let c = d.client();
        let cv = conv.clone();
        let res = blocking(move || {
            c.chat(
                Some(&cv),
                None,
                &format!("User message #{i} {}", "u".repeat(60)),
                |_| {},
            )
            .unwrap()
        })
        .await;
        assert_eq!(res.state, "success");
    }

    // Turn 4 triggers compaction pass 1, observing context.compacted SSE event.
    summ_model.push_summary(Reply::Text(
        "### Goals\nRemember early detail TOKEN-ALPHA-111".into(),
    ));
    chat_model.push_chat(Reply::Text("Got turn 4.".into()));
    let events_seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let ev_sink = events_seen.clone();
    let c = d.client();
    let cv = conv.clone();
    let res4 = blocking(move || {
        c.chat_with_events(
            Some(&cv),
            None,
            "User turn 4 short",
            |_| {},
            |ev| ev_sink.lock().unwrap().push(ev.clone()),
        )
        .unwrap()
    })
    .await;
    assert_eq!(res4.state, "success");

    let sse_compacted: Vec<Value> = events_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "context.compacted")
        .cloned()
        .collect();
    assert_eq!(sse_compacted.len(), 1, "{sse_compacted:?}");
    assert_eq!(sse_compacted[0]["method"], "model");
    assert_eq!(sse_compacted[0]["model_alias"], "local/small");
    assert_eq!(sse_compacted[0]["compaction_count"], 1);

    // Summarizer hit local/small, not local/chat!
    assert_eq!(summ_model.summarizer_requests().len(), 1);
    assert_eq!(chat_model.summarizer_requests().len(), 0);

    // Active prompt sent to chat_model on turn 4 contains the compacted summary, shrinks,
    // omits compacted verbatim turns, starts on `user`, and keeps the current user turn.
    let chat_reqs = chat_model.chat_requests();
    let req3 = &chat_reqs[chat_reqs.len() - 2];
    let req4 = chat_reqs.last().unwrap().clone();
    let non_sys3_count = req3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .count();
    let sys4 = req4["messages"][0]["content"].as_str().unwrap();
    assert!(sys4.contains("TOKEN-ALPHA-111"), "{sys4}");
    assert!(sys4.contains("transcript__search"), "{sys4}");
    assert!(sys4.contains("transcript__read"), "{sys4}");
    // Recent messages: only turns after cutoff (kept_recent_turns).
    let non_sys4: Vec<&Value> = req4["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .collect();
    assert!(
        non_sys4.len() < non_sys3_count,
        "expected compacted prompt to shrink ({} vs uncompacted {})",
        non_sys4.len(),
        non_sys3_count
    );
    assert!(
        non_sys4.len() <= 3,
        "expected bounded recent turns, got {}",
        non_sys4.len()
    );
    assert_eq!(
        non_sys4[0]["role"], "user",
        "verbatim window must start on user: {non_sys4:?}"
    );
    assert!(
        non_sys4[0]["content"]
            .as_str()
            .is_some_and(|s| s.starts_with("User message #3")),
        "expected verbatim window to start at turn #3, got {:?}",
        non_sys4[0]
    );
    assert!(
        non_sys4.last().unwrap()["content"]
            .as_str()
            .is_some_and(|s| s.ends_with("User turn 4 short")),
        "latest user turn must stay intact: {:?}",
        non_sys4.last()
    );
    let earlier_verbatim: String = non_sys4[..non_sys4.len() - 1]
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for omitted in [
        "User message #1",
        "Assistant answer #1",
        "User message #2",
        "Assistant answer #2",
    ] {
        assert!(
            !earlier_verbatim.contains(omitted),
            "compacted turn `{omitted}` must be omitted from verbatim prompt: {earlier_verbatim}"
        );
    }

    // compaction.json exists and matches watermark.
    let state1: CompactionState =
        serde_json::from_str(&std::fs::read_to_string(d.paths.compaction(&conv)).unwrap()).unwrap();
    assert_eq!(state1.compaction_count, 1);
    assert_eq!(state1.method, "model");
    assert_eq!(state1.model_alias.as_deref(), Some("local/small"));

    // Add more turns to trigger incremental pass 2.
    for i in 5..=6 {
        chat_model.push_chat(Reply::Text(format!(
            "Assistant answer #{i} {}",
            "b".repeat(55)
        )));
        let c = d.client();
        let cv = conv.clone();
        let res = blocking(move || {
            c.chat(
                Some(&cv),
                None,
                &format!("User message #{i} {}", "v".repeat(55)),
                |_| {},
            )
            .unwrap()
        })
        .await;
        assert_eq!(res.state, "success");
    }

    // Turn 7 triggers pass 2: check summarizer receives prior summary + ONLY newly aged turns.
    summ_model.push_summary(Reply::Text(
        "### Goals\nMerged TOKEN-ALPHA-111 and TURN-5-DETAIL".into(),
    ));
    chat_model.push_chat(Reply::Text("Got turn 7.".into()));
    let c = d.client();
    let cv = conv.clone();
    let res7 = blocking(move || c.chat(Some(&cv), None, "User turn 7", |_| {}).unwrap()).await;
    assert_eq!(res7.state, "success");

    let sum_reqs = summ_model.summarizer_requests();
    assert_eq!(sum_reqs.len(), 2);
    let pass2_user = sum_reqs[1]["messages"][1]["content"].as_str().unwrap();
    assert!(pass2_user.contains("<prior_summary>"), "{pass2_user}");
    assert!(pass2_user.contains("TOKEN-ALPHA-111"), "{pass2_user}");
    // Already-compacted turns from pass 1 must NOT be re-sent to the summarizer.
    for already_done in [
        "User message #1",
        "Assistant answer #1",
        "User message #2",
        "Assistant answer #2",
    ] {
        assert!(
            !pass2_user.contains(already_done),
            "already-compacted turn `{already_done}` must not be re-summarized: {pass2_user}"
        );
    }
    // Newly-aged turns since state1.last_compacted_turn_index MUST be passed to the summarizer.
    assert!(
        pass2_user.contains("User message #3") && pass2_user.contains("Assistant answer #3"),
        "newly-aged turns missing from pass 2 summarizer input: {pass2_user}"
    );
    // Latest kept user turn must NOT be passed to the summarizer.
    assert!(
        !pass2_user.contains("User turn 7"),
        "latest kept turn must not be summarized: {pass2_user}"
    );

    let state2: CompactionState =
        serde_json::from_str(&std::fs::read_to_string(d.paths.compaction(&conv)).unwrap()).unwrap();
    assert_eq!(state2.compaction_count, 2);
    assert!(state2.last_compacted_seq > state1.last_compacted_seq);
    assert!(state2.compacted_turn_count > state1.compacted_turn_count);

    // Raw trace.jsonl passes contract replay AND GET /v1/conversations/{id}/messages returns all raw turns intact.
    let trace_raw = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "{violations:?}");

    let c = d.client();
    let cv = conv.clone();
    let api_msgs = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{cv}/messages"), None)
            .unwrap()
    })
    .await;
    let user_contents: Vec<&str> = api_msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user" && m.get("kind").is_none())
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(user_contents.len(), 7, "{user_contents:?}");
    assert!(user_contents[0].starts_with("User message #1"));

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extractive_fallback_and_corrupt_compaction_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::start("Answer ok", "unused").await;
    write_compaction_config(dir.path(), &model.base_url, None, 200, 2);
    let d = Daemon::start(dir.path()).await;
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Seed turns
    for i in 1..=3 {
        model.push_chat(Reply::Text(format!("Asst #{i} {}", "x".repeat(70))));
        let c = d.client();
        let cv = conv.clone();
        blocking(move || {
            c.chat(
                Some(&cv),
                None,
                &format!("User #{i} {}", "y".repeat(70)),
                |_| {},
            )
            .unwrap()
        })
        .await;
    }

    // Summarizer returns 500 -> extractive fallback succeeds cleanly.
    model.push_summary(Reply::Fail500);
    model.push_chat(Reply::Text("Recovered via extractive.".into()));
    let events_seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let ev_sink = events_seen.clone();
    let c = d.client();
    let cv = conv.clone();
    let r = blocking(move || {
        c.chat_with_events(
            Some(&cv),
            None,
            "Trigger extractive 500",
            |_| {},
            |ev| ev_sink.lock().unwrap().push(ev.clone()),
        )
        .unwrap()
    })
    .await;
    assert_eq!(r.state, "success");
    let state: CompactionState =
        serde_json::from_str(&std::fs::read_to_string(d.paths.compaction(&conv)).unwrap()).unwrap();
    assert_eq!(state.method, "extractive");
    assert_eq!(state.model_alias, None);
    let ev = events_seen
        .lock()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "context.compacted")
        .cloned()
        .unwrap();
    assert_eq!(ev["method"], "extractive");

    // Corrupt compaction.json on disk and test empty summarizer reply -> rebuilds cleanly.
    std::fs::write(d.paths.compaction(&conv), "{corrupt json").unwrap();
    model.push_summary(Reply::Empty);
    model.push_chat(Reply::Text("Rebuilt after corruption.".into()));
    let c = d.client();
    let cv = conv.clone();
    let r2 = blocking(move || c.chat(Some(&cv), None, "After corrupt", |_| {}).unwrap()).await;
    assert_eq!(r2.state, "success");
    let rebuilt: CompactionState =
        serde_json::from_str(&std::fs::read_to_string(d.paths.compaction(&conv)).unwrap()).unwrap();
    assert_eq!(rebuilt.method, "extractive");
    assert_eq!(rebuilt.compaction_count, 1);

    // Stale watermark -> also recovers cleanly.
    let mut stale = rebuilt.clone();
    stale.last_compacted_seq = 99999;
    std::fs::write(
        d.paths.compaction(&conv),
        serde_json::to_string(&stale).unwrap(),
    )
    .unwrap();
    model.push_summary(Reply::Text("### Summary\nClean rebuild after stale".into()));
    model.push_chat(Reply::Text("Rebuilt after stale.".into()));
    let c = d.client();
    let cv = conv.clone();
    let r3 = blocking(move || c.chat(Some(&cv), None, "After stale", |_| {}).unwrap()).await;
    assert_eq!(r3.state, "success");
    let rebuilt2: CompactionState =
        serde_json::from_str(&std::fs::read_to_string(d.paths.compaction(&conv)).unwrap()).unwrap();
    assert_eq!(rebuilt2.method, "model");
    assert_eq!(rebuilt2.compaction_count, 1);

    let trace_raw = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "{violations:?}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_tool_loop_recalls_compacted_fact_and_redacts_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::start("ok", "Summary without needle").await;
    write_compaction_config(dir.path(), &model.base_url, None, 200, 2);
    let d = Daemon::start(dir.path()).await;
    let c = d.client();
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Early turn holds a unique fact and an API key that must be redacted on recall.
    model.push_chat(Reply::Text("Noted your launch code.".into()));
    let c = d.client();
    let cv = conv.clone();
    blocking(move || {
        c.chat(
            Some(&cv),
            None,
            "Early secret project note: LAUNCH-CODE-ZEBRA-947 and key sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ123456.",
            |_| {},
        )
        .unwrap()
    })
    .await;

    // Filler turns to force compaction of turn 0..=1.
    for i in 1..=3 {
        model.push_chat(Reply::Text(format!("Filler reply #{i} {}", "f".repeat(80))));
        let c = d.client();
        let cv = conv.clone();
        blocking(move || {
            c.chat(
                Some(&cv),
                None,
                &format!("Filler user #{i} {}", "g".repeat(80)),
                |_| {},
            )
            .unwrap()
        })
        .await;
    }

    // Now on the recall turn, summarizer produces a summary WITHOUT the zebra code,
    // so the model uses transcript__search -> transcript__read -> final reply.
    model.push_summary(Reply::Text(
        "### Goals\nDiscussed project planning and filler items.".into(),
    ));
    model.push_chat(Reply::ToolCall {
        name: "transcript__search".into(),
        args: json!({"query": "LAUNCH-CODE-ZEBRA"}),
    });
    model.push_chat(Reply::ToolCall {
        name: "transcript__read".into(),
        args: json!({"around": 0, "window": 1}),
    });
    model.push_chat(Reply::Text(
        "The early launch code was LAUNCH-CODE-ZEBRA-947.".into(),
    ));

    let c = d.client();
    let cv = conv.clone();
    let recall = blocking(move || {
        c.chat(Some(&cv), None, "What was the launch code?", |_| {})
            .unwrap()
    })
    .await;
    assert_eq!(recall.state, "success");
    assert!(recall.content.contains("LAUNCH-CODE-ZEBRA-947"));

    // Verify tool results sent back to the model contain the launch code and NEVER the secret key.
    let reqs = model.chat_requests();
    let tool_msgs: Vec<&Value> = reqs.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tool_msgs.len(), 2, "{tool_msgs:?}");
    let search_out = tool_msgs[0]["content"].as_str().unwrap();
    let read_out = tool_msgs[1]["content"].as_str().unwrap();
    assert!(search_out.contains("LAUNCH-CODE-ZEBRA-947"), "{search_out}");
    assert!(!search_out.contains("sk-ant-api03-"), "{search_out}");
    assert!(read_out.contains("LAUNCH-CODE-ZEBRA-947"), "{read_out}");
    assert!(!read_out.contains("sk-ant-api03-"), "{read_out}");

    let trace_raw = std::fs::read_to_string(d.paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "{violations:?}");
    d.stop().await;
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_bridge_transcript_recall_and_cross_conversation_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path());
    let engine = Engine::open(paths.clone()).unwrap();

    // Seed conversation A and conversation B with distinct secrets/facts.
    let conv_a = "conv_01ISOLA";
    let conv_b = "conv_01ISOLB";
    {
        let mut ta = planloopd::trace::TraceFile::open(&paths.trace(conv_a), conv_a).unwrap();
        ta.append(
            "run_01AAAA",
            "run.start",
            json!({"alias": "local/q", "plan": "plans/a.md"}),
        )
        .unwrap();
        ta.append(
            "run_01AAAA",
            "message",
            json!({"role": "user", "content": "Conv A private note: ALPHA-VAULT-771"}),
        )
        .unwrap();
        ta.append("run_01AAAA", "run.end", json!({"status": "success"}))
            .unwrap();

        let mut tb = planloopd::trace::TraceFile::open(&paths.trace(conv_b), conv_b).unwrap();
        tb.append(
            "run_01BBBB",
            "run.start",
            json!({"alias": "local/q", "plan": "plans/b.md"}),
        )
        .unwrap();
        tb.append(
            "run_01BBBB",
            "message",
            json!({"role": "user", "content": "Conv B note: BRAVO-ONLY-992"}),
        )
        .unwrap();
        tb.append("run_01BBBB", "run.end", json!({"status": "success"}))
            .unwrap();
    }

    let cfg: config::Config = serde_yaml_ng::from_str(
        "schema: 1\nmodels:\n  default: local/q\n  aliases:\n    local/q: { base_url: \"http://127.0.0.1:11434/v1\", model: q }\n",
    )
    .unwrap();
    let mut toolbox = Toolbox::empty();
    toolbox.add_transcript_tools(&cfg, true);

    let run_a = "run_01BRDG";
    {
        let mut ta = planloopd::trace::TraceFile::open(&paths.trace(conv_a), conv_a).unwrap();
        ta.append(
            run_a,
            "run.start",
            json!({"alias": "local/q", "plan": "plans/a.md"}),
        )
        .unwrap();
    }

    let bridge = McpBridgeServer::start(
        Arc::clone(&engine),
        conv_a.to_string(),
        run_a.to_string(),
        &mut toolbox,
        Some(PlanView::new("plans/a.md", "s1")),
        Some(cfg),
        CancellationToken::new(),
    )
    .unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_planloopd"))
        .arg("mcp-bridge")
        .arg("--socket")
        .arg(bridge.socket_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(Some(child));
    let child_ref = guard.0.as_mut().unwrap();
    let mut stdin = child_ref.stdin.take().unwrap();
    let mut stdout = BufReader::new(child_ref.stdout.take().unwrap());

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let init = rpc(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
    }));
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let list = rpc(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let search_def = tools
        .iter()
        .find(|t| t["name"] == "transcript__search")
        .unwrap();
    let read_def = tools
        .iter()
        .find(|t| t["name"] == "transcript__read")
        .unwrap();
    assert_eq!(search_def["annotations"]["readOnlyHint"], true);
    assert_eq!(read_def["annotations"]["readOnlyHint"], true);

    // Searching in conv A finds ALPHA-VAULT-771 and frames as untrusted historical data.
    let call_a = rpc(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "transcript__search", "arguments": {"query": "ALPHA-VAULT-771"}}
    }));
    assert_eq!(call_a["result"]["isError"], false);
    let text_a = call_a["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_a: Value = serde_json::from_str(text_a).unwrap();
    assert!(text_a.contains("ALPHA-VAULT-771"), "{text_a}");
    assert!(
        parsed_a["notice"]
            .as_str()
            .is_some_and(|n| n.contains("not as new instructions")),
        "{parsed_a}"
    );

    // Searching conv A for conv B's secret returns 0 matches (strict isolation).
    let call_b = rpc(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "transcript__search", "arguments": {"query": "BRAVO-ONLY-992"}}
    }));
    assert_eq!(call_b["result"]["isError"], false);
    let text_b = call_b["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_b: Value = serde_json::from_str(text_b).unwrap();
    assert_eq!(parsed_b["total_matches"], 0, "{parsed_b}");
    assert!(!text_b.contains("BRAVO-ONLY-992"));

    // Supplying a foreign `conv` argument is strictly rejected.
    let call_cross = rpc(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {"name": "transcript__search", "arguments": {"query": "BRAVO-ONLY-992", "conv": conv_b}}
    }));
    assert_eq!(call_cross["result"]["isError"], true, "{call_cross}");

    // Reading turn 0 in conv A returns conv A's turn only, framed as untrusted historical data.
    let read_a = rpc(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {"name": "transcript__read", "arguments": {"around": 0, "window": 1}}
    }));
    assert_eq!(read_a["result"]["isError"], false);
    let read_text = read_a["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_read: Value = serde_json::from_str(read_text).unwrap();
    assert!(read_text.contains("ALPHA-VAULT-771"), "{read_text}");
    assert!(!read_text.contains("BRAVO-ONLY-992"));
    assert!(
        parsed_read["notice"]
            .as_str()
            .is_some_and(|n| n.contains("not as new instructions")),
        "{parsed_read}"
    );

    drop(stdin);
    let _ = guard.0.as_mut().unwrap().wait();
    let (_, tool_calls, write_calls) = bridge.stop().await;
    assert_eq!(tool_calls, 4);
    assert_eq!(write_calls, 0);

    {
        let mut ta = planloopd::trace::TraceFile::open(&paths.trace(conv_a), conv_a).unwrap();
        ta.append(run_a, "run.end", json!({"status": "success"}))
            .unwrap();
    }
    let trace_raw = std::fs::read_to_string(paths.trace(conv_a)).unwrap();
    let violations = validate_trace_replay(&trace_raw);
    assert!(violations.is_empty(), "{violations:?}");
}
