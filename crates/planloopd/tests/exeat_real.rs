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

static REAL_EXEAT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    // Both real-exeat tests point the in-process planloopd at their daemon through the
    // process-wide EXEAT_SOCKET variable, so they must not overlap.
    let _serial = REAL_EXEAT_LOCK.lock().await;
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
// ---------------------------------------------------------------------------
// Claude coding-stage flags reach the process the real exeat daemon spawns.
//
// The planloop_e2e rig has no container backend, so it cannot start a sandbox. This test runs
// the real `exeat daemon` binary (same pinned exeat checkout CI builds the rig from) against a
// recording stand-in for `docker` placed first on PATH. The stand-in answers the engine calls
// exeat makes while starting and launching, and appends every argv it receives to a log, so
// the test can read the exact command exeat handed to the container runtime.
// ---------------------------------------------------------------------------

const FAKE_DOCKER: &str = r#"#!/bin/sh
# Recording stand-in for docker: logs argv, answers the calls exeat's proxy-container mode makes.
log="$FAKE_DOCKER_LOG"
( printf '%s' "$1"; shift; for a in "$@"; do printf '\t%s' "$a"; done; printf '\n' ) >> "$log"
case "$1" in
  info) echo "Docker Desktop"; exit 0 ;;
  network)
    case "$2" in
      inspect) echo '[{"Subnet":"172.30.0.0/24","Gateway":"127.0.0.1"}]'; exit 0 ;;
      *) exit 0 ;;
    esac ;;
  run) echo "0123456789abcdef0123456789abcdef"; exit 0 ;;
  wait) sleep 1; echo 0; exit 0 ;;
  logs) echo "Implemented the change."; exit 0 ;;
  inspect)
    case "$*" in
      *NetworkSettings.Networks*)
        n=$(grep "^network	create	--ipv6=false	--internal" "$log" | tail -1 | cut -f5)
        printf '{"%s":{"IPAddress":"172.30.0.3"}}\n' "$n"; exit 0 ;;
      *) echo "true"; exit 0 ;;
    esac ;;
  *) exit 0 ;;
esac
"#;

/// The real `exeat daemon`, killed on drop.
struct RealExeat {
    child: Child,
    socket: PathBuf,
    docker_log: PathBuf,
    daemon_log: PathBuf,
}

impl Drop for RealExeat {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl RealExeat {
    fn start(bin: &Path, policy_src: &Path, home: &Path, bin_dir: &Path) -> RealExeat {
        let state = home.join(".exeat");
        std::fs::create_dir_all(state.join("policies")).unwrap();
        std::fs::copy(policy_src, state.join("policies/claude.yaml")).unwrap();
        let secrets = state.join("secrets.env");
        std::fs::write(&secrets, format!("ANTHROPIC_API_KEY={FAKE_ANTHROPIC}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::create_dir_all(bin_dir).unwrap();
        let docker = bin_dir.join("docker");
        std::fs::write(&docker, FAKE_DOCKER).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let docker_log = home.join("docker-argv.log");
        let daemon_log = home.join("exeat-daemon.log");
        let path = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let log = std::fs::File::create(&daemon_log).unwrap();
        let child = Command::new(bin)
            .args(["daemon", "--backend", "docker"])
            .env_clear()
            .env("HOME", home)
            .env("PATH", path)
            .env("FAKE_DOCKER_LOG", &docker_log)
            // proxy-container mode works the same on Linux and macOS and needs no host firewall.
            .env("EXEAT_NET_MODE", "proxy-container")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start the real exeat daemon");
        let socket = state.join("exeat.sock");
        for _ in 0..600 {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            socket.exists(),
            "exeat daemon did not open its socket:\n{}",
            std::fs::read_to_string(&daemon_log).unwrap_or_default()
        );
        RealExeat {
            child,
            socket,
            docker_log,
            daemon_log,
        }
    }

    /// Argv of every `docker run` that started the Claude image, from the agent binary on.
    fn claude_launches(&self) -> Vec<Vec<String>> {
        let text = std::fs::read_to_string(&self.docker_log).unwrap_or_default();
        text.lines()
            .map(|l| l.split('\t').map(str::to_string).collect::<Vec<_>>())
            .filter(|argv: &Vec<String>| {
                argv.first().map(String::as_str) == Some("run")
                    && argv.iter().any(|a| a == "exeat-claude:local")
            })
            .map(|argv| {
                // The sandbox command follows the image: sh -c <wrapper> exeat-run <agent argv...>
                let img = argv.iter().position(|a| a == "exeat-claude:local").unwrap();
                let tail = &argv[img + 1..];
                match tail.iter().position(|a| a == "exeat-run") {
                    Some(i) => tail[i + 1..].to_vec(),
                    None => tail.to_vec(),
                }
            })
            .collect()
    }
}

/// Minimal scripted OpenAI-compatible model: the first call returns the plan, later calls
/// approve the review.
async fn start_scripted_model() -> String {
    use axum::{routing::post, Router};
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::body::Bytes| {
            let calls = calls.clone();
            async move {
                let _ = body;
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let content = if n == 0 {
                    "## Goal\nReturn 42.\n\n## Deliverables\n- `src/lib.rs`\n\n## Verify\n- `true`\n\n## Steps\n- [ ] Write src/lib.rs\n"
                } else {
                    r#"{"verdict":"approve","summary":"Looks good.","blockers":[]}"#
                };
                let sse = format!(
                    "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices": [{"index": 0, "delta": {"content": content}}]}),
                    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
                );
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

const MOCK_EXEAT_MCP_PY: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys

project = os.getcwd()
args = sys.argv[1:]
for i, a in enumerate(args):
    if a == "--project" and i + 1 < len(args):
        project = args[i + 1]

def respond(req_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        respond(req_id, {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-exeat-mcp", "version": "0"},
        })
    elif method == "tools/list":
        respond(req_id, {
            "tools": [
                {
                    "name": "read",
                    "description": "Read a file",
                    "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
                    "annotations": {"readOnlyHint": True}
                },
                {
                    "name": "write",
                    "description": "Write a file",
                    "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]},
                    "annotations": {"readOnlyHint": False}
                },
                {
                    "name": "exec",
                    "description": "Run a shell command",
                    "inputSchema": {"type": "object", "properties": {"command": {"type": "string"}, "timeout_secs": {"type": "integer"}}, "required": ["command"]},
                    "annotations": {"readOnlyHint": False}
                }
            ]
        })
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name")
        targs = params.get("arguments", {})
        if name == "write":
            rel = targs["path"].lstrip("/")
            full = os.path.join(project, rel)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as f:
                f.write(targs["content"])
            respond(req_id, {"content": [{"type": "text", "text": f"wrote {rel}"}], "isError": False})
        elif name == "read":
            rel = targs["path"].lstrip("/")
            full = os.path.join(project, rel)
            try:
                with open(full, "r", encoding="utf-8") as f:
                    data = f.read()
                respond(req_id, {"content": [{"type": "text", "text": data}], "isError": False})
            except Exception as e:
                respond(req_id, {"content": [{"type": "text", "text": f"error: {e}"}], "isError": True})
        elif name == "exec":
            cmd = targs["command"]
            # Mirror real exeat mcp (crates/exeat-cli/src/mcp.rs, exec) byte for byte:
            # text only, "exit code N\n<stdout>[stderr]\n<stderr>", a newline added after
            # stdout when it lacks one, and isError on any non-zero exit. No structuredContent.
            p = subprocess.run(["sh", "-c", cmd], cwd=project, capture_output=True)
            sout = p.stdout.decode("utf-8", "surrogateescape")
            serr = p.stderr.decode("utf-8", "surrogateescape")
            text = "exit code %d\n" % p.returncode
            if sout:
                text += sout
                if not sout.endswith("\n"):
                    text += "\n"
            if serr.strip():
                text += "[stderr]\n" + serr
            # Real exeat mcp clips every tool result to 60,000 characters.
            if len(text) > 60000:
                text = text[:60000] + "\n[cut at 60000 characters]"
            respond(req_id, {
                "content": [{"type": "text", "text": text}],
                "isError": p.returncode != 0
            })
        else:
            respond(req_id, {"content": [{"type": "text", "text": f"unknown tool {name}"}], "isError": True})
"#;

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 0 }\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    ] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs EXEAT_E2E_RIG (built from the pinned exeat checkout)"]
async fn claude_coding_stage_flags_reach_the_process_real_exeat_spawns() {
    let _serial = REAL_EXEAT_LOCK.lock().await;
    let rig_bin = std::env::var("EXEAT_E2E_RIG")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| panic!("EXEAT_E2E_RIG is not set"));
    // <exeat>/target/debug/examples/planloop_e2e -> <exeat>/target/debug/exeat, unless
    // EXEAT_E2E_BIN names the binary.
    let exeat_bin = std::env::var_os("EXEAT_E2E_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(&rig_bin)
                .parent()
                .and_then(Path::parent)
                .map(|d| d.join("exeat"))
                .unwrap_or_default()
        });
    // CI builds only the rig from the pinned checkout, so build the exeat binary here when
    // it is missing (or set EXEAT_E2E_BIN).
    if !exeat_bin.is_file() && std::env::var_os("EXEAT_E2E_BIN").is_none() {
        if let Some(root) = exeat_bin
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
        {
            let status = Command::new("cargo")
                .args(["build", "-p", "exeat-cli"])
                .current_dir(root)
                .status();
            eprintln!("built exeat-cli in {}: {status:?}", root.display());
        }
    }
    assert!(
        exeat_bin.is_file(),
        "real exeat binary not found at {} (build it with `cargo build -p exeat-cli` in the pinned exeat checkout, or set EXEAT_E2E_BIN)",
        exeat_bin.display()
    );
    // The checkout root holds policies/claude.yaml: <exeat>/target/debug/exeat -> <exeat>.
    let exeat_root = exeat_bin
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf();
    let policy_src = std::env::var_os("EXEAT_E2E_POLICY")
        .map(PathBuf::from)
        .unwrap_or_else(|| exeat_root.join("policies/claude.yaml"));
    assert!(policy_src.is_file(), "missing {}", policy_src.display());

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("planloop");
    let proj = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    init_git_repo(&proj);
    let mcp = tmp.path().join("mock-exeat-mcp.py");
    std::fs::write(&mcp, MOCK_EXEAT_MCP_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let exeat = RealExeat::start(&exeat_bin, &policy_src, &home, &tmp.path().join("bin"));
    std::env::set_var("EXEAT_SOCKET", &exeat.socket);

    let model = start_scripted_model().await;
    let cfg = format!(
        r#"schema: 1
models:
  default: local/m
  aliases:
    local/m: {{ base_url: "{model}", model: "qwen2.5-coder:7b" }}
conversations:
  auto_title: false
exeat:
  tools:
    project: "{proj}"
    command: "{mcp}"
workflows:
  coding:
    enabled: always
    cross_family: off
    roles:
      planner: ["local/m"]
      coder: ["agent/claude"]
      reviewer: ["local/m"]
      rereviewer: ["local/m"]
    verify:
      commands: ["true"]
      planner_commands: never
"#,
        proj = proj.display(),
        mcp = mcp.display(),
    );
    assert!(planloop_contract::validate_config_yaml(&cfg).is_empty());
    std::fs::write(root.join("config.yaml"), &cfg).unwrap();

    let daemon = Daemon::start(&root).await;
    let c = daemon.client();
    let conv = tokio::task::spawn_blocking(move || c.create_conversation().unwrap())
        .await
        .unwrap();
    let c2 = daemon.client();
    let posted = tokio::task::spawn_blocking(move || {
        c2.call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&json!({"content": "Return 42 in src/lib.rs", "workflow": "code"})),
        )
        .unwrap()
    })
    .await
    .unwrap();
    let run_id = posted["run"].as_str().unwrap().to_string();
    let c3 = daemon.client();
    let run = tokio::task::spawn_blocking(move || {
        for _ in 0..2400 {
            let v = c3.call("GET", &format!("/v1/runs/{run_id}"), None).unwrap();
            if v["state"] != "running" && v["state"] != "queued" {
                return v;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("run did not finish");
    })
    .await
    .unwrap();

    let launches = exeat.claude_launches();
    let context = format!(
        "run: {run}\nlaunches: {launches:?}\nexeat daemon log:\n{}\ndocker log:\n{}",
        std::fs::read_to_string(&exeat.daemon_log).unwrap_or_default(),
        std::fs::read_to_string(&exeat.docker_log).unwrap_or_default()
    );
    assert_eq!(
        launches.len(),
        1,
        "expected one Claude coding launch\n{context}"
    );
    let argv = &launches[0];
    assert_eq!(
        argv.first().map(String::as_str),
        Some("claude"),
        "{context}"
    );
    assert_eq!(
        argv.iter().filter(|a| a.as_str() == "claude").count(),
        1,
        "claude must not be passed twice\n{context}"
    );
    let tools = argv
        .iter()
        .position(|a| a == "--allowedTools")
        .unwrap_or_else(|| panic!("--allowedTools missing\n{context}"));
    assert_eq!(
        argv.get(tools + 1).map(String::as_str),
        Some("Bash,Edit,Write,Read,Glob,Grep,MultiEdit,NotebookEdit"),
        "{context}"
    );
    let modes: Vec<usize> = argv
        .iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == "--permission-mode")
        .map(|(i, _)| i)
        .collect();
    // exeat adds --permission-mode acceptEdits from the Claude policy's prompt_args, but only
    // since exeat e071409 (after the 65d84eb pin). Check it when the policy supplies it, and
    // always check planloop did not add a duplicate.
    let policy_text = std::fs::read_to_string(&policy_src).unwrap();
    if policy_text.contains("--permission-mode") && policy_text.contains("acceptEdits") {
        assert_eq!(
            modes.len(),
            1,
            "--permission-mode acceptEdits must come from exeat exactly once\n{context}"
        );
        assert_eq!(
            argv.get(modes[0] + 1).map(String::as_str),
            Some("acceptEdits"),
            "{context}"
        );
    } else {
        assert!(
            modes.is_empty(),
            "planloop must not send --permission-mode itself\n{context}"
        );
        eprintln!(
            "note: {} does not add --permission-mode acceptEdits; checked that planloop sends none",
            policy_src.display()
        );
    }
    let p = argv.iter().position(|a| a == "-p").expect("-p");
    assert!(
        tools < p && modes.iter().all(|m| *m < p),
        "flags must precede -p\n{context}"
    );
    daemon.stop().await;
}
