//! M5: frontier aliases through exeat's egress (E1), against a mock exeat that implements the
//! egress contract: discovery in /v1/health, exact placeholder credentials, per-provider path
//! allow-lists, 403 egress_denied, 429 egress_cap_exceeded with Retry-After, 502 egress_upstream.

use std::collections::HashMap;
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// (provider, path, headers, body) of one egress request.
type Call = (String, String, HashMap<String, String>, Value);

#[derive(Clone, Default)]
struct Exeat {
    providers: Arc<Mutex<Vec<String>>>,
    capability: Arc<Mutex<bool>>,
    calls: Arc<Mutex<Vec<Call>>>,
    /// Bodies sent to the usage routes, in order.
    usage_calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// Tokens used today of the 200,000, when not all of them.
    used: Arc<Mutex<Option<u64>>>,
    /// Input tokens Claude counts for a request, when not 21.
    input: Arc<Mutex<Option<u64>>>,
}

fn allowed(provider: &str, path: &str) -> bool {
    match provider {
        "anthropic" => ["v1/messages", "v1/messages/count_tokens", "v1/models"].contains(&path),
        "openai" => ["v1/chat/completions", "v1/responses", "v1/models"].contains(&path),
        "xai" => [
            "v1/chat/completions",
            "v1/responses",
            "v1/messages",
            "v1/models",
        ]
        .contains(&path),
        "gemini" | "openrouter" => ["v1/chat/completions", "v1/models"].contains(&path),
        _ => false,
    }
}

fn denied(code: &str) -> Response {
    (StatusCode::FORBIDDEN, axum::Json(json!({"error":{"type":"egress_denied","code":code,"message":format!("denied: {code}")}}))).into_response()
}

/// The checks exeat makes on every egress request.
fn check(st: &Exeat, provider: &str, path: &str, h: &HeaderMap) -> Option<Response> {
    let get = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    if !st.providers.lock().unwrap().iter().any(|p| p == provider) {
        return Some(denied("unknown_provider"));
    }
    if get("x-exeat-client") != "planloopd" {
        return Some(denied("client_not_allowed"));
    }
    let cred_ok = match provider {
        "anthropic" => {
            get("x-api-key") == "exeat-egress-anthropic-placeholder"
                && get("authorization").is_empty()
        }
        p => {
            get("authorization") == format!("Bearer exeat-egress-{p}-placeholder")
                && get("x-api-key").is_empty()
        }
    };
    if !cred_ok {
        return Some(denied("bad_credential"));
    }
    if !allowed(provider, path) {
        return Some(denied("path_not_allowed"));
    }
    None
}

fn sse(events: Vec<Value>, done: bool) -> Response {
    let mut chunks: Vec<Result<Bytes, Infallible>> = events
        .into_iter()
        .map(|e| Ok(Bytes::from(format!("data: {e}\n\n"))))
        .collect();
    if done {
        chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    }
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

async fn egress(
    State(st): State<Exeat>,
    AxPath((provider, path)): AxPath<(String, String)>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let headers: HashMap<String, String> = h
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    st.calls
        .lock()
        .unwrap()
        .push((provider.clone(), path.clone(), headers, v.clone()));
    if let Some(r) = check(&st, &provider, &path, &h) {
        return r;
    }
    match v["model"].as_str().unwrap_or("") {
        "denied-model" => return denied("model_not_allowed"),
        "capped" => {
            return Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .header("retry-after", "3600")
                .body(Body::from(json!({"error":{"type":"egress_cap_exceeded","code":"daily_tokens","limit":200000,"used":200512,"resets_at":"2026-12-12T08:00:00Z"}}).to_string()))
                .unwrap()
        }
        "down" => return (StatusCode::BAD_GATEWAY, axum::Json(json!({"error":{"type":"egress_upstream","code":"connect_failed"}}))).into_response(),
        _ => {}
    }
    let wants_tool = v["tools"].is_array() && !body_has_tool_result(&v);
    if provider == "anthropic" {
        let input = st.input.lock().unwrap().unwrap_or(21);
        let mut ev = vec![
            json!({"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":input,"output_tokens":1}}}),
        ];
        if wants_tool {
            ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}));
            ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Let me look."}}));
            ev.push(json!({"type":"content_block_stop","index":0}));
            ev.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"musterbook__memory__search","input":{}}}));
            ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}));
            ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"surf\"}"}}));
            ev.push(json!({"type":"content_block_stop","index":1}));
            ev.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":17}}));
        } else {
            ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}));
            ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from "}}));
            ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Claude."}}));
            ev.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}));
        }
        ev.push(json!({"type":"message_stop"}));
        return sse(ev, false);
    }
    // One that takes no marks says so.
    if v["model"] == "qwen/qwen-plus" && v.to_string().contains("cache_control") {
        let e = json!({"error": {"message": "messages.0.content: cache_control is not supported"}});
        return (StatusCode::BAD_REQUEST, axum::Json(e)).into_response();
    }
    let mut usage = json!({"prompt_tokens": 30, "completion_tokens": 4});
    if provider == "openrouter" {
        usage["cost"] = json!(0.0001);
        usage["prompt_tokens_details"] = json!({"cached_tokens": 20, "cache_write_tokens": 6});
    }
    sse(
        vec![
            json!({"choices":[{"index":0,"delta":{"content":format!("Hello from {provider}.")}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":usage}),
        ],
        true,
    )
}

fn body_has_tool_result(v: &Value) -> bool {
    v["messages"].as_array().into_iter().flatten().any(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["type"] == "tool_result")
    })
}

async fn models(
    State(st): State<Exeat>,
    AxPath(provider): AxPath<String>,
    h: HeaderMap,
) -> Response {
    if let Some(r) = check(&st, &provider, "v1/models", &h) {
        return r;
    }
    axum::Json(
        json!({"data":[{"id":format!("{provider}-model-a")},{"id":format!("{provider}-model-b")}]}),
    )
    .into_response()
}

async fn health(State(st): State<Exeat>) -> Response {
    let mut caps = vec!["approvals"];
    if *st.capability.lock().unwrap() {
        caps.push("egress.v1");
    }
    axum::Json(json!({"ok":true,"name":"exeat","session":"ses_1","capabilities":caps,"egress":{"providers":st.providers.lock().unwrap().clone()}})).into_response()
}

/// exeat's `GET /v1/usage`, and the limit routes, which answer with it.
fn exeat_usage(limit: u64) -> Value {
    json!({
        "day": "2026-12-18", "resets_at": "2026-12-19T00:00:00Z",
        "min_tokens": 10000, "max_tokens": 1000000000u64,
        "clients": {"planloopd": {
            "input_tokens": 180000, "output_tokens": 20000, "tokens": 200000,
            "limit": limit, "daily_limit": 200000, "policy_limit": 200000, "raised_today": limit - 200000,
            "models": {"claude-haiku-5-5": {"input_tokens": 180000, "output_tokens": 20000}},
        }},
    })
}

async fn usage_get(State(st): State<Exeat>) -> Response {
    let mut v = exeat_usage(200_000);
    if let Some(used) = *st.used.lock().unwrap() {
        v["clients"]["planloopd"]["tokens"] = json!(used);
    }
    axum::Json(v).into_response()
}

async fn usage_limit(State(st): State<Exeat>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.usage_calls
        .lock()
        .unwrap()
        .push(("limit".into(), v.clone()));
    if v["daily_tokens"].as_u64().is_some_and(|t| t < 10_000) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "a daily token limit must be between 10000 and 1000000000"}),
            ),
        )
            .into_response();
    }
    axum::Json(exeat_usage(200_000)).into_response()
}

async fn usage_raise(State(st): State<Exeat>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.usage_calls
        .lock()
        .unwrap()
        .push(("raise".into(), v.clone()));
    axum::Json(exeat_usage(200_000 + v["tokens"].as_u64().unwrap_or(0))).into_response()
}

async fn start_exeat(sock: &Path) -> Exeat {
    let st = Exeat::default();
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/usage", get(usage_get))
        .route("/v1/usage/limit", axum::routing::put(usage_limit))
        .route("/v1/usage/raise", post(usage_raise))
        .route("/v1/egress/{provider}/v1/models", get(models))
        .route("/v1/egress/{provider}/{*path}", post(egress))
        .with_state(st.clone());
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    st
}

const MCP: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\),"method".*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"m","version":"0"}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"memory.search","description":"Search","inputSchema":{"type":"object","properties":{"query":{"type":"string"}}}}]}}\n' "$id" ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"Goldenwest at 6 AM"}],"isError":false}}\n' "$id" ;;
  esac
done
"#;

struct Daemon {
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start(root: &Path) -> Daemon {
        let paths = Paths::under(root);
        let (tx, rx) = oneshot::channel::<()>();
        let sock = paths.socket.clone();
        let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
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
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn chat(
    d: &Daemon,
    alias: &'static str,
    text: &'static str,
) -> Result<planloop_client::ChatResult, String> {
    let c = d.client();
    tokio::task::spawn_blocking(move || c.chat(None, Some(alias), text, |_| {}))
        .await
        .unwrap()
}

fn trace(root: &Path, conv: &str) -> Vec<Value> {
    let text =
        std::fs::read_to_string(root.join("sessions").join(conv).join("trace.jsonl")).unwrap();
    let v = validate_trace_replay(&text);
    assert!(v.is_empty(), "{v:?}\n{text}");
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// One test: EXEAT_SOCKET is process-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frontier_aliases_through_exeat_egress() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let sock = dir.path().join("exeat.sock");
    let ex = start_exeat(&sock).await;
    std::env::set_var("EXEAT_SOCKET", &sock);
    let mcp = dir.path().join("mcp.sh");
    std::fs::write(&mcp, MCP).unwrap();
    std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = String::from(
        "schema: 1\nmodels:\n  default: frontier/gpt\n  aliases:\n    frontier/claude: { via: exeat, provider: anthropic, model: claude-sonnet }\n    frontier/gpt: { via: exeat, provider: openai, model: gpt-x }\n    frontier/grok: { via: exeat, provider: xai, model: grok-x }\n    frontier/gemini: { via: exeat, provider: gemini, model: gemini-x }\n    frontier/denied: { via: exeat, provider: openai, model: denied-model }\n    frontier/capped: { via: exeat, provider: xai, model: capped }\n    frontier/down: { via: exeat, provider: openai, model: down }\n    router/flash: { via: exeat, provider: openrouter, model: qwen/qwen3.8-flash }\n    router/plus: { via: exeat, provider: openrouter, model: qwen/qwen-plus }\n    router/deep: { via: exeat, provider: openrouter, model: deepseek/deepseek-v4.1-flash }\nconversations:\n  auto_title: false\n"
    );
    assert!(planloop_contract::validate_config_yaml(&cfg).is_empty());
    std::fs::write(root.join("config.yaml"), &cfg).unwrap();
    let d = Daemon::start(&root).await;

    // 1. discovery: no egress.v1 capability → blocked with the E1 error, nothing sent
    *ex.providers.lock().unwrap() = vec![
        "openai".into(),
        "xai".into(),
        "anthropic".into(),
        "gemini".into(),
    ];
    let e = chat(&d, "frontier/gpt", "hi").await.unwrap_err();
    assert!(e.contains("E1"), "{e}");
    // capability but provider not listed → still blocked
    *ex.capability.lock().unwrap() = true;
    *ex.providers.lock().unwrap() = vec!["xai".into()];
    let e = chat(&d, "frontier/gpt", "hi").await.unwrap_err();
    assert!(e.contains("E1") && e.contains("openai"), "{e}");
    assert!(
        ex.calls.lock().unwrap().is_empty(),
        "discovery never probes egress routes"
    );
    *ex.providers.lock().unwrap() = vec![
        "openai".into(),
        "xai".into(),
        "anthropic".into(),
        "gemini".into(),
        "openrouter".into(),
    ];
    // Refresh planloopd's cached exeat health snapshot after mutating the mock server in-place.
    let c_refresh = d.client();
    tokio::task::spawn_blocking(move || {
        c_refresh
            .call(
                "PUT",
                "/v1/models/default",
                Some(&json!({"alias": "frontier/gpt"})),
            )
            .unwrap()
    })
    .await
    .unwrap();

    // 2. openai, xai and gemini through chat/completions with their exact placeholders
    for (alias, provider) in [
        ("frontier/gpt", "openai"),
        ("frontier/grok", "xai"),
        ("frontier/gemini", "gemini"),
    ] {
        let r = chat(&d, alias, "hello").await.unwrap();
        assert_eq!(r.state, "success", "{:?}", r.error);
        assert_eq!(r.content, format!("Hello from {provider}."));
        let (p, path, h, body) = ex.calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            (p.as_str(), path.as_str()),
            (provider, "v1/chat/completions")
        );
        assert_eq!(
            h["authorization"],
            format!("Bearer exeat-egress-{provider}-placeholder")
        );
        assert_eq!(h["x-exeat-client"], "planloopd");
        assert_eq!(body["stream"], true);
        let evs = trace(&root, &r.conv);
        let req = evs.iter().find(|e| e["type"] == "model.request").unwrap();
        assert_eq!(req["via"], "exeat");
        assert_eq!(req["provider"], provider);
        let resp = evs.iter().find(|e| e["type"] == "model.response").unwrap();
        assert_eq!(resp["input_tokens"], 30);
        let raw = std::fs::read_to_string(root.join("sessions").join(&r.conv).join("trace.jsonl"))
            .unwrap();
        assert!(
            !raw.contains("placeholder"),
            "credentials never reach the trace"
        );
    }

    // 3. anthropic through the Messages adapter, with a tool round trip
    let mut cfg2 = cfg.clone();
    cfg2.push_str(&format!(
        "tools:\n  plan_steps: false\n  mcp_servers:\n    musterbook: {{ command: \"{}\", trust: host }}\n",
        mcp.display()
    ));
    std::fs::write(root.join("config.yaml"), &cfg2).unwrap();
    *ex.used.lock().unwrap() = Some(1_000);
    let r = chat(&d, "frontier/claude", "where do I surf?")
        .await
        .unwrap();
    assert_eq!(r.state, "success", "{:?}", r.error);
    assert_eq!(r.content, "Hello from Claude.");
    let calls: Vec<_> = ex
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.0 == "anthropic")
        .cloned()
        .collect();
    assert_eq!(calls.len(), 2);
    let (_, path, h, first) = &calls[0];
    assert_eq!(path, "v1/messages");
    assert_eq!(h["x-api-key"], "exeat-egress-anthropic-placeholder");
    assert_eq!(h["anthropic-version"], "2023-06-01");
    assert!(!h.contains_key("authorization"));
    // The instructions are marked for the provider to store, and so is the newest message.
    assert!(first["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("You are Planloop"));
    let mark = json!({"type": "ephemeral"});
    assert_eq!(first["system"][0]["cache_control"], mark);
    assert_eq!(first["messages"][0]["content"][0]["cache_control"], mark);
    assert_eq!(first["messages"][0]["role"], "user");
    assert_eq!(first["tools"][0]["name"], "musterbook__memory__search");
    let second = &calls[1].3;
    let msgs = second["messages"].as_array().unwrap();
    let tu = &msgs[1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap()
        .clone();
    assert_eq!(tu["input"], json!({"query": "surf"}));
    let tr = &msgs[2]["content"][0];
    assert_eq!(tr["type"], "tool_result");
    assert_eq!(tr["tool_use_id"], tu["id"]);
    assert_eq!(tr["content"], "Goldenwest at 6 AM");
    let evs = trace(&root, &r.conv);
    let resp = evs.iter().find(|e| e["type"] == "model.response").unwrap();
    assert_eq!(
        (
            resp["input_tokens"].as_u64(),
            resp["output_tokens"].as_u64()
        ),
        (Some(21), Some(17))
    );

    // 3a. OpenRouter: marks for a model that needs them, a session for every one, and the same
    // request without them when they're refused (planloop#179).
    for (alias, marked, tries) in [
        ("router/flash", true, 1),
        ("router/deep", false, 1),
        ("router/plus", false, 2),
    ] {
        let before = ex.calls.lock().unwrap().len();
        let r = chat(&d, alias, "hello").await.unwrap();
        assert_eq!(r.content, "Hello from openrouter.", "{alias}");
        let calls = ex.calls.lock().unwrap()[before..].to_vec();
        assert_eq!(calls.len(), tries, "{alias}");
        let body = &calls.last().unwrap().3;
        assert_eq!(body.to_string().contains("cache_control"), marked);
        assert_eq!(body["session_id"].is_string(), tries == 1);
        assert!(!body.to_string().contains(&r.conv));
        let evs = trace(&root, &r.conv);
        let resp = evs.iter().find(|e| e["type"] == "model.response").unwrap();
        assert_eq!(resp["cached_input_tokens"], 20);
        assert_eq!(resp["cache_write_tokens"], 6);
        assert_eq!(resp["input_tokens"], 30);
    }

    // 3b. Today's limit is nearly used up in the middle of a run: it ends with what it did so
    // far and what an app needs to offer more, and asks for no more tokens (kip#219).
    *ex.used.lock().unwrap() = Some(199_900);
    let before = ex.calls.lock().unwrap().len();
    let r = chat(&d, "frontier/claude", "where do I surf?")
        .await
        .unwrap();
    assert_eq!(r.state, "error");
    assert!(r.content.contains("I had to stop"), "{}", r.content);
    assert!(r.content.contains("Let me look."), "{}", r.content);
    assert_eq!(ex.calls.lock().unwrap().len(), before + 1);
    let evs = trace(&root, &r.conv);
    let end = evs.iter().find(|e| e["type"] == "run.end").unwrap();
    assert_eq!(end["early_stop"]["why"], "usage");
    assert_eq!(end["limit"]["limit"], 200000.0);
    assert_eq!(end["limit"]["used"], 199900.0);

    // 3c. A request near its amount ($5, or 3M tokens where the price isn't known) is held, and
    // goes on in the same run once the person sets more (kip#219).
    *ex.used.lock().unwrap() = Some(1_000);
    *ex.input.lock().unwrap() = Some(3_000_000);
    let answer_when_asked = |answers: &'static [&'static str]| {
        let c = d.client();
        std::thread::spawn(move || {
            let ask = loop {
                let v = c.call("GET", "/v1/approvals", None).unwrap();
                if let Some(a) = v["approvals"].as_array().and_then(|a| a.first()).cloned() {
                    break a;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let path = format!("/v1/approvals/{}/answer", ask["id"].as_str().unwrap());
            let said = answers
                .iter()
                .map(|t| c.call("POST", &path, Some(&json!({"text": t}))).is_ok())
                .collect::<Vec<_>>();
            (ask, said)
        })
    };
    let before = ex.calls.lock().unwrap().len();
    // An amount that's already used up is turned down, and the question stays.
    let person = answer_when_asked(&["$4", "$20"]);
    let r = chat(&d, "frontier/claude", "where do I surf?")
        .await
        .unwrap();
    let (ask, said) = person.join().unwrap();
    assert_eq!(said, [false, true]);
    assert_eq!(ask["kind"], "question");
    assert_eq!(ask["options"][0], "Add $5");
    assert_eq!(ask["spend"]["limit_usd"], 5.0);
    assert_eq!(ask["spend"]["used_usd"], 5.0);
    assert_eq!(r.state, "success", "{:?}", r.error);
    assert_eq!(r.content, "Hello from Claude.");
    assert_eq!(
        ex.calls.lock().unwrap().len(),
        before + 2,
        "nothing is done twice"
    );
    trace(&root, &r.conv);

    // Finish Now: it answers with what it has, and says why it isn't finished.
    let person = answer_when_asked(&["Finish Now"]);
    let r = chat(&d, "frontier/claude", "where do I surf?")
        .await
        .unwrap();
    person.join().unwrap();
    assert_eq!(r.state, "error");
    assert!(!r.content.is_empty());
    let evs = trace(&root, &r.conv);
    let end = evs.iter().find(|e| e["type"] == "run.end").unwrap();
    assert_eq!(end["early_stop"]["why"], "spend");

    // Off in Settings: nobody is asked.
    let c = d.client();
    let u = tokio::task::spawn_blocking(move || {
        let on = c.call("GET", "/v1/usage", None).unwrap();
        assert_eq!(on["request_limit"]["usd"], 5.0);
        c.call("PUT", "/v1/usage/request-limit", Some(&json!({"usd": 0})))
            .unwrap_err();
        c.call(
            "PUT",
            "/v1/usage/request-limit",
            Some(&json!({"usd": null})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert!(u["request_limit"]["usd"].is_null());
    let r = chat(&d, "frontier/claude", "where do I surf?")
        .await
        .unwrap();
    assert_eq!(r.state, "success", "{:?}", r.error);
    *ex.input.lock().unwrap() = None;
    *ex.used.lock().unwrap() = None;
    std::fs::write(root.join("config.yaml"), &cfg).unwrap();

    // 4. 403 model_not_allowed: an error with a reason, never retried
    let before = ex.calls.lock().unwrap().len();
    let r = chat(&d, "frontier/denied", "hi").await.unwrap();
    assert_eq!(r.state, "error");
    assert!(
        r.error.as_deref().unwrap().contains("model_not_allowed"),
        "{:?}",
        r.error
    );
    assert_eq!(
        ex.calls.lock().unwrap().len(),
        before + 1,
        "no retry after a 403"
    );
    let evs = trace(&root, &r.conv);
    let end = evs.iter().find(|e| e["type"] == "run.end").unwrap();
    assert_eq!(end["reason"], "egress_denied:model_not_allowed");

    // 5. 429 cap: resets_at surfaced, never retried
    let before = ex.calls.lock().unwrap().len();
    let r = chat(&d, "frontier/capped", "hi").await.unwrap();
    assert_eq!(r.state, "error");
    let err = r.error.unwrap();
    assert!(
        err.contains("2026-12-12T08:00:00Z")
            && err.contains("daily_tokens")
            && err.contains("3600"),
        "{err}"
    );
    assert_eq!(ex.calls.lock().unwrap().len(), before + 1);
    let evs = trace(&root, &r.conv);
    let note = evs
        .iter()
        .find(|e| e["type"] == "message" && e["role"] == "system")
        .unwrap();
    assert_eq!(note["reason"], "egress_cap_exceeded:daily_tokens");
    assert_eq!(note["resets_at"], "2026-12-12T08:00:00Z");
    // The run record tells an app which limit stopped it, for its raise card.
    let c = d.client();
    let run_path = format!("/v1/runs/{}", r.run);
    let run = tokio::task::spawn_blocking(move || c.call("GET", &run_path, None).unwrap())
        .await
        .unwrap();
    assert_eq!(run["limit"]["kind"], "tokens");
    assert_eq!(run["limit"]["limit"], 200000.0);
    assert_eq!(run["limit"]["used"], 200512.0);
    assert_eq!(run["limit"]["resets_at"], "2026-12-12T08:00:00Z");

    // 5b. Today's use and the limit, in an app's words, and changing it
    let c = d.client();
    let u = tokio::task::spawn_blocking(move || c.call("GET", "/v1/usage", None).unwrap())
        .await
        .unwrap();
    assert_eq!(u["available"], true);
    assert_eq!(u["used"], 200000);
    assert_eq!(u["limit"], 200000);
    assert_eq!(u["standard_limit"], 200000);
    assert_eq!(u["cost_usd"], 0.028);
    assert_eq!(u["cost_complete"], true);
    assert_eq!(u["models"][0]["model"], "claude-haiku-5-5");
    let c = d.client();
    let u = tokio::task::spawn_blocking(move || {
        c.call("POST", "/v1/usage/raise", Some(&json!({"tokens": 200000})))
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(u["limit"], 400000);
    assert_eq!(u["raised_today"], 200000);
    let c = d.client();
    tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            "/v1/usage/limit",
            Some(&json!({"daily_tokens": null})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    let c = d.client();
    let bad = tokio::task::spawn_blocking(move || {
        c.call("PUT", "/v1/usage/limit", Some(&json!({"daily_tokens": 5})))
    })
    .await
    .unwrap();
    let bad = bad.unwrap_err();
    assert!(
        bad.contains("between 10,000 and 1 billion") && !bad.contains("exeat"),
        "{bad}"
    );
    assert_eq!(
        *ex.usage_calls.lock().unwrap(),
        vec![
            (
                "raise".to_string(),
                json!({"client": "planloopd", "tokens": 200000})
            ),
            (
                "limit".to_string(),
                json!({"client": "planloopd", "daily_tokens": null})
            ),
            (
                "limit".to_string(),
                json!({"client": "planloopd", "daily_tokens": 5})
            ),
        ]
    );

    // 6. 502 upstream
    let r = chat(&d, "frontier/down", "hi").await.unwrap();
    assert!(r.error.unwrap().contains("connect_failed"));

    // 7. model listing through GET /v1/egress/{provider}/v1/models
    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    assert_eq!(
        m["egress"]["models"]["openai"]["models"],
        json!(["openai-model-a", "openai-model-b"])
    );
    assert_eq!(
        m["egress"]["models"]["anthropic"]["models"][0],
        "anthropic-model-a"
    );
    let claude = m["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "frontier/claude")
        .unwrap()
        .clone();
    assert_eq!(claude["available"], true);
    d.stop().await;
}
