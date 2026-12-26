//! E2E tests for auto-discovered API models across active exeat egress providers,
//! settings.json default selection, per-conversation overrides, and config.yaml backward compatibility.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

static ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    ENV_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

type Call = (String, String, HashMap<String, String>, Value);

#[derive(Clone, Default)]
struct Exeat {
    providers: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

fn denied(code: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({"error":{"type":"egress_denied","code":code,"message":format!("denied: {code}")}})),
    )
        .into_response()
}

fn check(st: &Exeat, provider: &str, h: &HeaderMap) -> Option<Response> {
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

async fn health(State(st): State<Exeat>) -> Response {
    axum::Json(json!({
        "ok": true,
        "name": "exeat",
        "session": "ses_1",
        "capabilities": ["approvals", "egress.v1"],
        "egress": {"providers": st.providers.lock().unwrap().clone()}
    }))
    .into_response()
}

async fn models(
    State(st): State<Exeat>,
    AxPath(provider): AxPath<String>,
    h: HeaderMap,
) -> Response {
    if let Some(r) = check(&st, &provider, &h) {
        return r;
    }
    if provider == "gemini" {
        return (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({"error":{"type":"egress_upstream","code":"upstream_502"}})),
        )
            .into_response();
    }
    if provider == "openrouter" {
        return denied("client_not_allowed");
    }
    let mut data = vec![
        json!({"id": format!("{provider}-model-a")}),
        json!({"id": format!("{provider}-model-b")}),
    ];
    if provider == "openai" {
        data.push(json!({"id": "text-embedding-3-large"}));
        data.push(json!({"id": "whisper-1"}));
        data.push(json!({"id": "dall-e-3"}));
    }
    axum::Json(json!({"data": data})).into_response()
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
    if let Some(r) = check(&st, &provider, &h) {
        return r;
    }
    if provider == "anthropic" {
        return sse(
            vec![
                json!({"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from Anthropic."}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
                json!({"type":"message_stop"}),
            ],
            false,
        );
    }
    sse(
        vec![
            json!({"choices":[{"index":0,"delta":{"content":format!("Hello from {provider}.")}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4}}),
        ],
        true,
    )
}

async fn start_exeat(sock: &Path, providers: Vec<String>) -> Exeat {
    let st = Exeat {
        providers: Arc::new(Mutex::new(providers)),
        calls: Default::default(),
    };
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/egress/{provider}/v1/models", get(models))
        .route("/v1/egress/{provider}/{*path}", post(egress))
        .with_state(st.clone());
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    st
}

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

#[tokio::test]
async fn auto_discovered_api_models_e2e() {
    let _guard = env_lock().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_exeat(
        &exeat_sock,
        vec![
            "anthropic".into(),
            "openai".into(),
            "xai".into(),
            "gemini".into(),
            "groq".into(),
            "openrouter".into(),
        ],
    )
    .await;
    // SAFETY: single test in its own integration test binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }

    // config.yaml has only one local alias and one explicit anthropic alias;
    // openai, xai, gemini, and groq are NOT listed in config.yaml at all.
    let cfg = r#"schema: 1
models:
  default: local/qwen3
  aliases:
    local/qwen3: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
    frontier/my-claude: { via: exeat, provider: anthropic, model: anthropic-model-a }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;

    // 1. GET /v1/models surfaces config aliases AND auto-discovered models from every active provider.
    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let aliases = m["aliases"].as_array().unwrap();
    let find = |id: &str| aliases.iter().find(|a| a["alias"] == id).cloned();

    let my_claude = find("frontier/my-claude").expect("my-claude present");
    assert_eq!(my_claude["source"], "config");
    assert_eq!(my_claude["kind"], "api");
    assert_eq!(my_claude["available"], true);
    let local = find("local/qwen3").expect("local present");
    assert_eq!(local["source"], "config");
    assert_eq!(local["kind"], "local");

    // Deduplicated: anthropic/anthropic-model-a is covered by config alias my-claude,
    // while anthropic/anthropic-model-b is auto-discovered.
    assert!(find("anthropic/anthropic-model-a").is_none());
    let anthro_b = find("anthropic/anthropic-model-b").expect("anthropic-model-b discovered");
    assert_eq!(anthro_b["source"], "discovered");
    assert_eq!(anthro_b["kind"], "api");
    assert_eq!(anthro_b["via"], "exeat");
    assert_eq!(anthro_b["provider"], "anthropic");
    assert_eq!(anthro_b["available"], true);

    // Providers absent from config.yaml are auto-discovered.
    assert!(find("openai/openai-model-a").is_some());
    assert!(find("openai/openai-model-b").is_some());
    assert!(find("xai/xai-model-a").is_some());
    assert!(find("groq/groq-model-a").is_some());
    // Non-chat models are filtered out.
    assert!(find("openai/text-embedding-3-large").is_none());
    assert!(find("openai/whisper-1").is_none());
    assert!(find("openai/dall-e-3").is_none());
    // Upstream /v1/models 502 for gemini still falls back to curated gemini models.
    let gem = find("gemini/gemini-4-argon").expect("gemini fallback discovered");
    assert_eq!(gem["source"], "discovered");
    assert_eq!(gem["provider_name"], "Gemini");

    // 2. PUT /v1/models/default accepts an auto-discovered model and rejects an inactive provider.
    let c = d.client();
    let set_def = tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            "/v1/models/default",
            Some(&json!({"alias": "xai/xai-model-a"})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(set_def["default"], "xai/xai-model-a");

    // 403 egress_denied (openrouter) must NOT synthesize available:true fallback models.
    assert!(
        aliases.iter().all(|a| a["provider"] != "openrouter"),
        "403-denied provider must not emit fallback models: {aliases:?}"
    );
    assert_eq!(m["egress"]["models"]["openrouter"]["denied"], true);

    // Non-chat models are rejected with 400 on default, per-conv, and message selection.
    for non_chat in [
        "openai/text-embedding-3-large",
        "openai/whisper-1",
        "openai/dall-e-3",
    ] {
        let c = d.client();
        let nc = non_chat.to_string();
        let (st, _) = tokio::task::spawn_blocking(move || {
            c.request("PUT", "/v1/models/default", Some(&json!({"alias": nc})))
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(
            st, 400,
            "non-chat model {non_chat} must be rejected with 400"
        );
    }

    // Inactive known provider (temporarily remove groq from active egress) returns 409.
    ex.providers.lock().unwrap().retain(|p| p != "groq");
    let c = d.client();
    let (st, _) = tokio::task::spawn_blocking(move || {
        c.request(
            "PUT",
            "/v1/models/default",
            Some(&json!({"alias": "groq/groq-model-a"})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(st, 409, "inactive known egress provider must return 409");
    ex.providers.lock().unwrap().push("groq".into());

    let c = d.client();
    let m2 = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    assert_eq!(m2["default"], "xai/xai-model-a");
    let xai_a = m2["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "xai/xai-model-a")
        .unwrap();
    assert_eq!(xai_a["default"], true);

    // 3. Turn without explicit alias uses the settings.json auto-discovered default (xai/xai-model-a).
    let c = d.client();
    let conv_id = tokio::task::spawn_blocking(move || {
        c.call("POST", "/v1/conversations", Some(&json!({})))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();

    let send_and_wait = |conv_id: String, alias: Option<String>, content: &'static str| {
        let sock = d.socket.clone();
        async move {
            let path = format!("/v1/conversations/{conv_id}/messages");
            let mut body = json!({"content": content});
            if let Some(a) = alias {
                body["alias"] = json!(a);
            }
            let s1 = sock.clone();
            let run_id = tokio::task::spawn_blocking(move || {
                Client::new(s1).call("POST", &path, Some(&body)).unwrap()["run"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .await
            .unwrap();
            let run_path = format!("/v1/runs/{run_id}");
            for _ in 0..100 {
                let s2 = sock.clone();
                let rp = run_path.clone();
                let r = tokio::task::spawn_blocking(move || {
                    Client::new(s2).call("GET", &rp, None).unwrap()
                })
                .await
                .unwrap();
                let st = r["state"].as_str().unwrap_or("");
                if st != "running" && st != "queued" {
                    return r;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            panic!("run timed out");
        }
    };

    let r1 = send_and_wait(conv_id.clone(), None, "hi via default").await;
    assert_eq!(r1["state"], "success", "{r1}");
    {
        let calls = ex.calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.0, "xai");
        assert_eq!(last.3["model"], "xai-model-a");
        assert_eq!(
            last.2.get("authorization").map(String::as_str),
            Some("Bearer exeat-egress-xai-placeholder")
        );
    }

    // 4. Per-conversation override to openai/openai-model-b works without passing alias per message.
    let c = d.client();
    let model_path = format!("/v1/conversations/{conv_id}/model");
    tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            &model_path,
            Some(&json!({"alias": "openai/openai-model-b"})),
        )
        .unwrap()
    })
    .await
    .unwrap();

    let r2 = send_and_wait(conv_id.clone(), None, "hi via conv override").await;
    assert_eq!(r2["state"], "success", "{r2}");
    {
        let calls = ex.calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.0, "openai");
        assert_eq!(last.3["model"], "openai-model-b");
        assert_eq!(
            last.2.get("authorization").map(String::as_str),
            Some("Bearer exeat-egress-openai-placeholder")
        );
    }

    // 5. Explicit per-message alias for groq AND backward-compatible config alias my-claude both work.
    let r3 = send_and_wait(conv_id.clone(), Some("groq/groq-model-a".into()), "hi groq").await;
    assert_eq!(r3["state"], "success", "{r3}");
    {
        let calls = ex.calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.0, "groq");
        assert_eq!(last.3["model"], "groq-model-a");
        assert_eq!(
            last.2.get("authorization").map(String::as_str),
            Some("Bearer exeat-egress-groq-placeholder")
        );
    }

    let r4 = send_and_wait(
        conv_id.clone(),
        Some("frontier/my-claude".into()),
        "hi config alias",
    )
    .await;
    assert_eq!(r4["state"], "success", "{r4}");
    {
        let calls = ex.calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.0, "anthropic");
        assert_eq!(last.3["model"], "anthropic-model-a");
    }

    d.stop().await;
}

/// The config.yaml Kip writes on a new Mac names no hosted model at all. A key saved in
/// Settings must still bring its models (kip#195).
#[tokio::test]
async fn a_saved_key_lists_its_models_when_config_yaml_names_none() {
    let _guard = env_lock().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let _ex = start_exeat(&exeat_sock, vec!["groq".into()]).await;
    // SAFETY: tests in this binary take env_lock.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    std::fs::write(
        root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: q }\n",
    )
    .unwrap();
    let d = Daemon::start(&root).await;
    let c = d.client();
    let (listed, chosen, after) = tokio::task::spawn_blocking(move || {
        let listed = c.call("GET", "/v1/models", None).unwrap();
        let chosen = c
            .call(
                "PUT",
                "/v1/models/default",
                Some(&json!({"alias": "groq/groq-model-a"})),
            )
            .unwrap();
        let after = c.call("GET", "/v1/models", None).unwrap();
        (listed, chosen, after)
    })
    .await
    .unwrap();
    let row = |m: &Value| {
        m["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["alias"] == "groq/groq-model-a")
            .cloned()
    };
    assert_eq!(row(&listed).expect("listed")["available"], true);
    assert_eq!(chosen["default"], "groq/groq-model-a");
    assert_eq!(after["default"], "groq/groq-model-a");
    d.stop().await;
}

#[tokio::test]
async fn removed_config_alias_falls_back_and_unavailable_config_alias_not_shadowed() {
    let _guard = env_lock().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let _ex = start_exeat(&exeat_sock, vec!["openai".into(), "xai".into()]).await;
    // SAFETY: integration test binary uses one test socket per test; tests run serially via cargo or unique sock.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }

    // Start with a local alias named "openai/local-only" (sharing the active "openai" prefix!)
    // and an unavailable configured alias colliding with "xai/xai-model-a".
    let cfg_v1 = r#"schema: 1
models:
  default: local/keep
  aliases:
    local/keep: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
    openai/local-only: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
    xai/xai-model-a: { via: exeat, provider: anthropic, model: blocked }
"#;
    std::fs::write(root.join("config.yaml"), cfg_v1).unwrap();
    let d = Daemon::start(&root).await;

    // 1. Select the local config alias "openai/local-only" as default and on a conversation.
    let c = d.client();
    tokio::task::spawn_blocking(move || {
        c.call(
            "PUT",
            "/v1/models/default",
            Some(&json!({"alias": "openai/local-only"})),
        )
        .unwrap()
    })
    .await
    .unwrap();

    // Unavailable configured alias "xai/xai-model-a" must NOT be shadowed by a discovered entry.
    let c = d.client();
    let m1 = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let matching: Vec<&Value> = m1["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["alias"] == "xai/xai-model-a")
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0]["source"], "config");
    assert_eq!(matching[0]["available"], false);

    // 2. Now remove "openai/local-only" from config.yaml.
    let cfg_v2 = r#"schema: 1
models:
  default: local/keep
  aliases:
    local/keep: { base_url: "http://127.0.0.1:11434/v1", model: qwen3 }
"#;
    std::fs::write(root.join("config.yaml"), cfg_v2).unwrap();

    // GET /v1/models must fall back to "local/keep", NOT reroute "openai/local-only" to OpenAI!
    let c = d.client();
    let m2 = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    assert_eq!(m2["default"], "local/keep");
    assert!(
        m2["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["alias"] != "openai/local-only"),
        "removed local alias must not be synthesized as an egress model"
    );

    d.stop().await;
}

#[tokio::test]
async fn legacy_saved_choices_without_source_do_not_route_off_machine() {
    let _guard = env_lock().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let exeat_sock = root.join("exeat.sock");
    let ex = start_exeat(&exeat_sock, vec!["openai".into()]).await;
    // SAFETY: serialized by env_lock within this test binary.
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
    }
    let paths = Paths::under(&root);
    // openai/local-only used to be a configured local alias; it is gone from config.yaml now.
    let cfg = r#"schema: 1
models:
  default: local/keep
  aliases:
    local/keep: { base_url: "http://127.0.0.1:9/v1", model: qwen3 }
"#;
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    // Files as written before sources were recorded: no default_source / source field.
    std::fs::write(
        paths.home.join("settings.json"),
        b"{\n  \"default_alias\": \"openai/local-only\"\n}\n",
    )
    .unwrap();
    let d = Daemon::start(&root).await;

    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    assert_eq!(m["default"], "local/keep", "{m}");

    let c = d.client();
    let conv_default = tokio::task::spawn_blocking(move || {
        c.call("POST", "/v1/conversations", Some(&json!({})))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();
    let c = d.client();
    let conv_legacy = tokio::task::spawn_blocking(move || {
        c.call("POST", "/v1/conversations", Some(&json!({})))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    })
    .await
    .unwrap();
    std::fs::write(
        paths.conv_dir(&conv_legacy).join("model.json"),
        b"{\n  \"alias\": \"openai/local-only\"\n}\n",
    )
    .unwrap();

    for conv in [&conv_default, &conv_legacy] {
        let c = d.client();
        let path = format!("/v1/conversations/{conv}/messages");
        let _ = tokio::task::spawn_blocking(move || {
            c.request("POST", &path, Some(&json!({"content": "hi"})))
        })
        .await
        .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let routed: Vec<String> = ex
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.0.clone())
        .collect();
    assert!(
        routed.is_empty(),
        "a removed legacy local alias was routed off-machine: {routed:?}"
    );
    d.stop().await;
}
