//! M5 (and the E1 contract) against the real exeat daemon code, not a mock of it.
//!
//! The shipped `exeat daemon` binary cannot run on every box (it needs Docker or Apple
//! container) and has no upstream override, so this test drives a small rig built from exeat's
//! own `exeat_daemon::harness`: the same API router, the same egress handler, a real Unix
//! socket, a real policy and secrets file. Only the upstream providers are a local mock,
//! installed through exeat's test hook.
//!
//! `#[ignore]`d because the rig is not part of this repo; run it with `-- --ignored` and
//! `EXEAT_E2E_RIG` pointing at the built rig. When run without it, the test panics (it never
//! passes silently):
//!   cd <exeat checkout at 65d84eb97411625fb1a083feec4ba219575f4e1d> && cargo build -p exeat-daemon --example planloop_e2e --features test-harness
//!   EXEAT_E2E_RIG=<exeat>/target/debug/examples/planloop_e2e cargo test -p planloopd --test exeat_real -- --ignored
//!
//! The rig is `crates/exeat-daemon/examples/planloop_e2e.rs` in exeat. On startup it prints
//! `READY <socket>`, and this test waits for that line.
//!
//! Everything lives in a throwaway HOME (a temp dir). Only fake key values are used, and the
//! test asserts none of them (nor the placeholders) reach planloopd's trace.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::exeat::Client as Exeat;
use planloopd::model::egress_headers;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

const FAKE_OPENAI: &str = "sk-fake-e2e-notreal-0001";
const FAKE_ANTHROPIC: &str = "sk-ant-fake-e2e-notreal-0002";

fn policy(caps: &str) -> String {
    format!(
        r#"version: 1
default: deny
clients:
  planloopd:
    providers: [anthropic, openai, xai]
    models: ["claude-*", "gpt-*", "grok-*"]
{caps}
secrets:
  - id: openai
    env: OPENAI_API_KEY
    header: authorization
    prefix: "Bearer "
    hosts: [api.openai.com]
    optional: true
  - id: anthropic
    env: ANTHROPIC_API_KEY
    header: x-api-key
    hosts: [api.anthropic.com]
    optional: true
  - id: xai
    env: XAI_API_KEY
    header: authorization
    prefix: "Bearer "
    hosts: [api.x.ai]
    optional: true
"#
    )
}

/// The rig process, killed on drop.
struct Rig {
    child: Child,
    socket: PathBuf,
    state: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Rig {
    /// A fresh state dir under the throwaway HOME. The environment is cleared so no ambient
    /// real key can reach the daemon.
    fn start(rig: &str, home: &Path, name: &str, caps: &str, tokens_per_call: u64) -> Rig {
        let state = home.join(name).join(".exeat");
        std::fs::create_dir_all(&state).unwrap();
        let policy_path = state.join("policy.yaml");
        let secrets_path = state.join("secrets.env");
        std::fs::write(&policy_path, policy(caps)).unwrap();
        // xai is present and empty: an optional empty secret is not loaded, so exeat reports
        // no_upstream_key for it.
        std::fs::write(
            &secrets_path,
            format!(
                "OPENAI_API_KEY={FAKE_OPENAI}\nANTHROPIC_API_KEY={FAKE_ANTHROPIC}\nXAI_API_KEY=\n"
            ),
        )
        .unwrap();
        let mut child = Command::new(rig)
            .env_clear()
            .env("HOME", home.join(name))
            .arg(&state)
            .arg(&policy_path)
            .arg(&secrets_path)
            .arg(tokens_per_call.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the exeat rig");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let socket = PathBuf::from(
            line.trim()
                .strip_prefix("READY ")
                .unwrap_or_else(|| panic!("rig said {line:?}")),
        );
        Rig {
            child,
            socket,
            state,
        }
    }
    /// One record per request the mock upstream received.
    fn upstream(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.state.join("upstream.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn usage(&self) -> Value {
        let v: Value = serde_json::from_str(
            &std::fs::read_to_string(self.state.join("egress-usage.json")).unwrap(),
        )
        .unwrap();
        v["days"].as_object().unwrap().values().next().unwrap()["planloopd"].clone()
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
    sock: PathBuf,
    root: PathBuf,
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
            stop: Some(tx),
            handle,
            sock,
            root: root.to_path_buf(),
        }
    }
    fn client(&self) -> Client {
        Client::new(self.sock.clone())
    }
    async fn chat(&self, alias: &'static str, text: &'static str) -> planloop_client::ChatResult {
        let c = self.client();
        tokio::task::spawn_blocking(move || c.chat(None, Some(alias), text, |_| {}))
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{alias}: {e}"))
    }
    async fn chat_err(&self, alias: &'static str) -> String {
        let c = self.client();
        tokio::task::spawn_blocking(move || c.chat(None, Some(alias), "hi", |_| {}))
            .await
            .unwrap()
            .unwrap_err()
    }
    fn trace(&self, conv: &str) -> Vec<Value> {
        let text =
            std::fs::read_to_string(self.root.join("sessions").join(conv).join("trace.jsonl"))
                .unwrap();
        let v = validate_trace_replay(&text);
        assert!(v.is_empty(), "{v:?}\n{text}");
        for secret in [FAKE_OPENAI, FAKE_ANTHROPIC, "placeholder"] {
            assert!(
                !text.contains(secret),
                "a credential or placeholder reached the trace"
            );
        }
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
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

fn config(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    let cfg = "schema: 1\nmodels:\n  default: frontier/gpt\n  aliases:\n    frontier/gpt: { via: exeat, provider: openai, model: gpt-4o }\n    frontier/claude: { via: exeat, provider: anthropic, model: claude-sonnet-4-5 }\n    frontier/grok: { via: exeat, provider: xai, model: grok-4 }\n    frontier/denied: { via: exeat, provider: openai, model: o1 }\n    frontier/mystery: { via: exeat, provider: openai, model: gpt-unknown-9 }\nconversations:\n  auto_title: false\n";
    assert!(planloop_contract::validate_config_yaml(cfg).is_empty());
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
}

/// A raw egress request as planloopd would make it, with the headers overridden.
async fn raw(
    sock: &Path,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Value,
) -> (u16, Value, Option<String>) {
    let c = Exeat {
        socket: sock.to_path_buf(),
    };
    let s = c.stream(method, path, headers, &body).await.unwrap();
    let (status, retry) = (s.status, s.retry_after.clone());
    let text = s.text().await;
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::Null),
        retry,
    )
}

fn code(v: &Value) -> String {
    v["error"]["code"].as_str().unwrap_or("").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs EXEAT_E2E_RIG (exeat planloop_e2e rig)"]
async fn planloopd_against_the_real_exeat_egress() {
    let rig_bin = std::env::var("EXEAT_E2E_RIG")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            panic!("EXEAT_E2E_RIG is not set: point it at the built exeat planloop_e2e rig (see this file's header)")
        });
    assert!(
        Path::new(&rig_bin).is_file(),
        "EXEAT_E2E_RIG={rig_bin} is not a file (expected the built exeat planloop_e2e rig)"
    );
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("planloop");
    config(&root);

    // ---- A: generous caps ----
    let rig = Rig::start(
        &rig_bin,
        &home,
        "a",
        "    daily_token_cap: 2000000\n    daily_cost_cap_usd: 20",
        30,
    );
    std::env::set_var("EXEAT_SOCKET", &rig.socket);
    let ex = Exeat {
        socket: rig.socket.clone(),
    };

    // The health check advertises egress.v1, and only the providers that have a key.
    let h = ex.request("GET", "/v1/health", None).await.unwrap().json();
    assert!(
        h["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "egress.v1"),
        "{h}"
    );
    let mut providers: Vec<String> = ex.egress_providers().await;
    providers.sort();
    assert_eq!(
        providers,
        ["anthropic", "openai"],
        "xai has no key, so it is not listed"
    );

    // Contract probes with exact headers.
    let xai = || egress_headers("xai");
    let (st, body, _) = raw(
        &rig.socket,
        "POST",
        "/v1/egress/xai/v1/chat/completions",
        &xai(),
        json!({"model": "grok-4"}),
    )
    .await;
    assert_eq!(
        (st, code(&body).as_str()),
        (403, "no_upstream_key"),
        "{body}"
    );
    let mut wrong = egress_headers("openai");
    wrong.retain(|(k, _)| *k != "Authorization");
    wrong.push((
        "Authorization",
        "Bearer exeat-egress-openai-placeholdeX".into(),
    ));
    let (st, body, _) = raw(
        &rig.socket,
        "POST",
        "/v1/egress/openai/v1/chat/completions",
        &wrong,
        json!({"model": "gpt-4o"}),
    )
    .await;
    assert_eq!(
        (st, code(&body).as_str()),
        (403, "bad_credential"),
        "{body}"
    );
    let (st, body, _) = raw(
        &rig.socket,
        "POST",
        "/v1/egress/openai/v1/chat/completions",
        &egress_headers("openai"),
        json!({"model": "o1"}),
    )
    .await;
    assert_eq!(
        (st, code(&body).as_str()),
        (403, "model_not_allowed"),
        "{body}"
    );
    // GET is only for v1/models; any other method or path is path_not_allowed.
    let (st, body, _) = raw(
        &rig.socket,
        "GET",
        "/v1/egress/openai/v1/chat/completions",
        &egress_headers("openai"),
        json!({}),
    )
    .await;
    assert_eq!(
        (st, code(&body).as_str()),
        (403, "path_not_allowed"),
        "{body}"
    );
    let (st, body, _) = raw(
        &rig.socket,
        "POST",
        "/v1/egress/openai/v1/files",
        &egress_headers("openai"),
        json!({"model": "gpt-4o"}),
    )
    .await;
    assert_eq!(
        (st, code(&body).as_str()),
        (403, "path_not_allowed"),
        "{body}"
    );
    // The client tag is advisory but must be one token; a bad one is refused, never forwarded.
    let mut odd = egress_headers("openai");
    odd.retain(|(k, _)| *k != "x-exeat-client");
    odd.push(("x-exeat-client", "x".repeat(65)));
    let (st, body, _) = raw(
        &rig.socket,
        "POST",
        "/v1/egress/openai/v1/chat/completions",
        &odd,
        json!({"model": "gpt-4o"}),
    )
    .await;
    eprintln!("65-char x-exeat-client -> {st} {}", code(&body));
    assert_eq!(
        rig.upstream().len(),
        0,
        "denied calls never reach the upstream"
    );

    // planloopd: availability follows the health check.
    let d = Daemon::start(&root).await;
    let c = d.client();
    let m = tokio::task::spawn_blocking(move || c.call("GET", "/v1/models", None).unwrap())
        .await
        .unwrap();
    let avail = |a: &str| {
        m["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["alias"] == a)
            .unwrap()["available"]
            .clone()
    };
    assert_eq!(
        (
            avail("frontier/gpt"),
            avail("frontier/claude"),
            avail("frontier/grok")
        ),
        (json!(true), json!(true), json!(false)),
        "{m}"
    );
    assert_eq!(
        m["egress"]["models"]["openai"]["models"],
        json!(["gpt-mock"]),
        "{m}"
    );
    assert_eq!(
        m["egress"]["models"]["anthropic"]["models"],
        json!(["claude-sonnet-mock"]),
        "{m}"
    );
    let e = d.chat_err("frontier/grok").await;
    assert!(e.contains("xai"), "{e}");

    // A disallowed model: an error with a reason, not retried.
    let before = rig.upstream().len();
    let r = d.chat("frontier/denied", "hi").await;
    assert_eq!(r.state, "error");
    assert!(
        r.error.as_deref().unwrap().contains("model_not_allowed"),
        "{:?}",
        r.error
    );
    let end = d
        .trace(&r.conv)
        .into_iter()
        .find(|e| e["type"] == "run.end")
        .unwrap();
    assert_eq!(end["reason"], "egress_denied:model_not_allowed");
    assert_eq!(rig.upstream().len(), before);

    // Full streamed round trips through the real egress to the mock upstream.
    let r = d.chat("frontier/gpt", "hello").await;
    assert_eq!(
        (r.state.as_str(), r.content.as_str()),
        ("success", "Hello from mock gpt."),
        "{:?}",
        r.error
    );
    let resp = d
        .trace(&r.conv)
        .into_iter()
        .find(|e| e["type"] == "model.response")
        .unwrap();
    assert_eq!(
        (
            resp["input_tokens"].as_u64(),
            resp["output_tokens"].as_u64()
        ),
        (Some(15), Some(15))
    );
    let r = d.chat("frontier/claude", "hello").await;
    assert_eq!(
        (r.state.as_str(), r.content.as_str()),
        ("success", "Hello from mock claude."),
        "{:?}",
        r.error
    );
    // 13 input + 1 cache creation + 1 cache read: counted as input, like exeat's caps do.
    let resp = d
        .trace(&r.conv)
        .into_iter()
        .find(|e| e["type"] == "model.response")
        .unwrap();
    assert_eq!(
        (
            resp["input_tokens"].as_u64(),
            resp["output_tokens"].as_u64()
        ),
        (Some(15), Some(15))
    );

    // What the upstream saw: the real (fake) credential injected, nothing of ours forwarded.
    let up = rig.upstream();
    let chats: Vec<&Value> = up.iter().filter(|u| u["method"] == "POST").collect();
    assert_eq!(chats.len(), 2);
    let allowed = [
        "accept",
        "anthropic-version",
        "authorization",
        "x-api-key",
        "connection",
        "content-length",
        "content-type",
        "host",
    ];
    for u in &up {
        assert_eq!(u["injected_credential_ok"], true, "{u}");
        assert_eq!(u["client_header_leaked"], false);
        assert_eq!(u["placeholder_leaked"], false);
        for n in u["header_names"].as_array().unwrap() {
            assert!(
                allowed.contains(&n.as_str().unwrap()),
                "unexpected upstream header {n}"
            );
        }
    }
    assert_eq!(chats[0]["path"], "/v1/chat/completions");
    assert_eq!(chats[1]["path"], "/v1/messages");
    assert_eq!(chats[1]["anthropic_version"], "2023-06-01");
    // exeat's own accounting agrees with planloopd's: 30 tokens per call, two calls.
    let u = rig.usage();
    assert_eq!(
        (u["input_tokens"].as_u64(), u["output_tokens"].as_u64()),
        (Some(30), Some(30)),
        "{u}"
    );
    d.stop().await;
    drop(rig);

    // ---- B: a daily token cap that the third call hits ----
    let rig = Rig::start(&rig_bin, &home, "b", "    daily_token_cap: 100", 60);
    std::env::set_var("EXEAT_SOCKET", &rig.socket);
    let d = Daemon::start(&root).await;
    for _ in 0..2 {
        let r = d.chat("frontier/gpt", "hello").await;
        assert_eq!(r.state, "success", "{:?}", r.error);
    }
    let before = rig.upstream().len();
    let r = d.chat("frontier/gpt", "hello").await;
    assert_eq!(r.state, "error");
    let err = r.error.unwrap();
    assert!(
        err.contains("daily_tokens") && err.contains("100") && err.contains("120"),
        "{err}"
    );
    let evs = d.trace(&r.conv);
    let note = evs
        .iter()
        .find(|e| e["type"] == "message" && e["role"] == "system")
        .unwrap();
    assert_eq!(note["reason"], "egress_cap_exceeded:daily_tokens");
    let resets = note["resets_at"].as_str().unwrap();
    assert!(
        resets.ends_with("T00:00:00Z"),
        "next UTC midnight: {resets}"
    );
    assert_eq!(
        rig.upstream().len(),
        before,
        "a capped call is not forwarded, and not retried"
    );
    d.stop().await;
    drop(rig);

    // ---- C: a dollar cap with providers that report no cost ----
    // exeat no longer prices tokens itself: a dollar cap moves only on a cost the provider
    // reports (`usage.cost`). OpenAI reports none, so a $0.004 cap blocks nothing, no cost is
    // recorded, and the tokens still count toward the token cap.
    let rig = Rig::start(&rig_bin, &home, "c", "    daily_cost_cap_usd: 0.004", 60);
    std::env::set_var("EXEAT_SOCKET", &rig.socket);
    let d = Daemon::start(&root).await;
    for _ in 0..3 {
        let r = d.chat("frontier/mystery", "hello").await;
        assert_eq!(r.state, "success", "{:?}", r.error);
    }
    assert_eq!(rig.upstream().len(), 3, "every call is forwarded");
    let u = rig.usage();
    assert!(
        u["cost_micros"].as_u64().unwrap_or(0) == 0,
        "no reported cost, no dollars: {u}"
    );
    assert_eq!(
        u["input_tokens"].as_u64(),
        Some(90),
        "tokens still count: {u}"
    );
    assert_eq!(
        u["output_tokens"].as_u64(),
        Some(90),
        "tokens still count: {u}"
    );
    d.stop().await;
}
