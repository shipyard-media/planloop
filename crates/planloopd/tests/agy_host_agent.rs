//! Daemon-harness E2E tests for unmodified host Antigravity CLI (agy -p)
//! discovery, streaming chat turns, coding workflow stages, cancellation, and errors.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use axum::routing::{get, post};
use axum::Router;
use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

struct Daemon {
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Daemon {
    async fn start(root: &Path) -> Self {
        let paths = Paths::under(root);
        let sock = paths.socket.clone();
        let (stop, stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = serve(ServeOptions { paths, home: None }, async move {
                let _ = stop_rx.await;
            })
            .await;
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !sock.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sock.exists(), "planloopd socket never appeared");
        Self {
            sock,
            stop: Some(stop),
            task: Some(task),
        }
    }

    fn client(&self) -> Client {
        Client::new(self.sock.clone())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

async fn call(d: &Daemon, method: &str, path: &str, body: Option<Value>) -> Value {
    let c = d.client();
    let m = method.to_string();
    let p = path.to_string();
    tokio::task::spawn_blocking(move || c.call(&m, &p, body.as_ref()).unwrap())
        .await
        .unwrap()
}

async fn wait_run(d: &Daemon, run_id: &str) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let r = call(d, "GET", &format!("/v1/runs/{run_id}"), None).await;
        let state = r["state"].as_str().unwrap_or("");
        if matches!(state, "success" | "error" | "failed" | "cancelled") {
            return r;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "run {run_id} did not finish in time: {r}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn write_executable(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn start_mock_exeat_without_agy(sock: &Path) -> oneshot::Sender<()> {
    let _ = std::fs::remove_file(sock);
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async {
                axum::Json(json!({
                    "ok": true,
                    "name": "exeat",
                    "capabilities": ["egress.v1"],
                    "egress": {"providers": []}
                }))
            }),
        )
        .route(
            "/v1/setup",
            get(|| async {
                axum::Json(json!({
                    "ready": true,
                    "agents": []
                }))
            }),
        )
        .route(
            "/v1/addons",
            get(|| async { axum::Json(json!({"agents": []})) }),
        );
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

async fn start_mock_reviewer() -> (String, oneshot::Sender<()>) {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            axum::Json(json!({
                "id": "chatcmpl-rev",
                "object": "chat.completion",
                "model": "mock-reviewer",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "{\"verdict\":\"approve\",\"summary\":\"Looks good.\",\"findings\":[]}"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    (format!("http://{addr}/v1"), tx)
}

#[tokio::test]
async fn host_agy_cli_discovery_chat_coding_workflow_errors_and_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("planloop");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    // Initialize a real git repo in proj so the coding workflow runs cleanly.
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&proj)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(proj.join("README.md"), "# demo\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    let argv_log = tmp.path().join("agy-argv.log");
    let mode_file = tmp.path().join("agy-behavior.txt");
    std::fs::write(&mode_file, "ok").unwrap();

    let mock_agy = tmp.path().join("mock-agy");
    let script = format!(
        r#"#!/usr/bin/env sh
set -eu
if [ "${{1:-}}" = "models" ]; then
  echo "Fetching available models..." >&2
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
printf 'ARGS:' >> "{argv_log}"
for a in "$@"; do
  printf ' [%s]' "$a" >> "{argv_log}"
done
printf '\n' >> "{argv_log}"

BEHAVIOR="$(cat "{mode_file}")"
if [ "$BEHAVIOR" = "fail" ]; then
  echo "boom with secret sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" >&2
  exit 2
fi
if [ "$BEHAVIOR" = "sleep" ]; then
  sleep 30
  exit 0
fi

HAS_ACCEPT_EDITS=0
for a in "$@"; do
  if [ "$a" = "accept-edits" ]; then
    HAS_ACCEPT_EDITS=1
  fi
done

if [ "$BEHAVIOR" = "workflow" ]; then
  if [ "$HAS_ACCEPT_EDITS" = "1" ]; then
    printf 'OK\n' > hello.txt
    printf 'Implemented hello.txt\n'
  else
    printf '## Plan\n1. Create hello.txt with OK\n\n## Files\n- hello.txt\n'
  fi
  exit 0
fi

printf '\033[1;32mHello from host agy\033[0m key=sk-ant-api03-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n'
"#,
        argv_log = argv_log.display(),
        mode_file = mode_file.display(),
    );
    write_executable(&mock_agy, &script);

    // Run a mock exeat whose policy does not list agy (matching policies/default.yaml).
    let exeat_sock = tmp.path().join("exeat.sock");
    let _exeat_stop = start_mock_exeat_without_agy(&exeat_sock).await;
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
        std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);
    }

    let (reviewer_url, _rev_stop) = start_mock_reviewer().await;

    let cfg = format!(
        r#"schema: 1
models:
  default: local/reviewer
  aliases:
    local/reviewer:
      base_url: "{reviewer_url}"
      model: mock-reviewer
exeat:
  projects:
    - "{proj}"
workflows:
  coding:
    enabled: auto
    cross_family: prefer
    roles:
      planner:
        - agent/agy/gemini-4-neon-high
      coder:
        - agent/agy/gemini-4-hydrogen-high
      reviewer:
        - local/reviewer
    verify:
      commands:
        - "test -f hello.txt && grep -q OK hello.txt"
"#,
        proj = proj.display(),
    );
    std::fs::write(root.join("config.yaml"), cfg).unwrap();

    let d = Daemon::start(&root).await;

    // 1. GET /v1/models discovers unmodified host agy models with via = "host-cli".
    let m = call(&d, "GET", "/v1/models", None).await;
    let aliases = m["aliases"].as_array().unwrap();
    let neon = aliases
        .iter()
        .find(|a| a["alias"] == "agent/agy/gemini-4-neon-high")
        .expect("host agy neon-high discovered");
    assert_eq!(neon["via"], "host-cli");
    assert_eq!(neon["kind"], "subscription");
    assert_eq!(neon["provider_name"], "Antigravity");
    assert_eq!(neon["group"], "Antigravity");
    assert_eq!(neon["auth"], "subscription");
    assert_eq!(neon["agent_default"], true);
    assert!(
        aliases
            .iter()
            .any(|a| a["alias"] == "agent/agy/gemini-4-hydrogen-high"),
        "hydrogen-high also discovered"
    );

    // 2. Main chat turn invokes unmodified agy -p with ANSI stripping and secret redaction.
    let conv = call(&d, "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "Say hi",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let run_id = started["run"].as_str().unwrap();
    let finished = wait_run(&d, run_id).await;
    assert_eq!(finished["state"], "success", "{finished}");

    let msgs = call(
        &d,
        "GET",
        &format!("/v1/conversations/{conv}/messages"),
        None,
    )
    .await;
    let reply = msgs["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(reply.contains("Hello from host agy"), "reply={reply}");
    assert!(!reply.contains("\u{1b}["), "ANSI must be stripped: {reply}");
    assert!(
        !reply.contains("BBBBBBBBBBBBBBBBBBBB"),
        "secret must be redacted: {reply}"
    );

    let logged = std::fs::read_to_string(&argv_log).unwrap();
    assert!(logged.contains("[--output-format] [text]"), "{logged}");
    assert!(logged.contains("[--disable-slash-commands]"), "{logged}");
    assert!(
        logged.contains("[--model] [gemini-4-neon-high]"),
        "{logged}"
    );
    assert!(logged.contains("[-p]"), "{logged}");
    assert!(
        !logged.contains("[--mode]"),
        "chat must not pass --mode: {logged}"
    );
    assert!(
        !logged.contains("dangerously-skip-permissions"),
        "host agy must never pass bypass flag: {logged}"
    );

    // 3. Bare agent/agy chat turn with an image attachment defaults to gemini-4-neon-medium
    //    and passes --add-dir <conv>/attachments plus the on-disk .png path.
    std::fs::write(&argv_log, "").unwrap();
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let att_meta = planloopd::attachments::store(
        &Paths::under(&root),
        &conv,
        "receipt.png",
        Some("image/png"),
        &png_bytes,
    )
    .unwrap();
    let att_id = att_meta.id;
    let img_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "What is on this receipt?",
            "alias": "agent/agy",
            "attachments": [att_id]
        })),
    )
    .await;
    let img_run = wait_run(&d, img_started["run"].as_str().unwrap()).await;
    assert_eq!(img_run["state"], "success", "{img_run}");
    let img_logged = std::fs::read_to_string(&argv_log).unwrap();
    assert!(
        img_logged.contains("[--model] [gemini-4-neon-medium]"),
        "bare agent/agy chat must default to gemini-4-neon-medium: {img_logged}"
    );
    assert!(
        img_logged.contains("[--add-dir]") && img_logged.contains("attachments"),
        "image attachment must pass --add-dir to agy: {img_logged}"
    );
    assert!(
        img_logged.contains("receipt.png"),
        "prompt must reference the on-disk receipt.png path: {img_logged}"
    );

    // 4. Non-zero exit surfaces a redacted error cleanly.
    std::fs::write(&mode_file, "fail").unwrap();
    let fail_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "trigger error",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let fail_run = wait_run(&d, fail_started["run"].as_str().unwrap()).await;
    assert_eq!(fail_run["state"], "error", "{fail_run}");
    let err_str = fail_run["error"].as_str().unwrap_or("");
    assert!(err_str.contains("status 2"), "{err_str}");
    assert!(
        !err_str.contains("AAAAAAAAAAAAAAAAAAAA"),
        "stderr secret must be redacted: {err_str}"
    );

    // 5. Cancellation kills the running agy subprocess cleanly.
    std::fs::write(&mode_file, "sleep").unwrap();
    let cancel_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "hang please",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let cancel_id = cancel_started["run"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = call(&d, "POST", &format!("/v1/runs/{cancel_id}/cancel"), None).await;
    let cancelled = wait_run(&d, &cancel_id).await;
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");

    // 6. PLANLOOP_AGY_BIN=none disables host agy discovery.
    unsafe {
        std::env::set_var("PLANLOOP_AGY_BIN", "none");
    }
    let m_off = call(&d, "GET", "/v1/models", None).await;
    assert!(
        !m_off["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["alias"].as_str().unwrap_or("").starts_with("agent/agy")),
        "PLANLOOP_AGY_BIN=none must suppress host agy: {m_off}"
    );

    unsafe {
        std::env::remove_var("PLANLOOP_AGY_BIN");
        std::env::remove_var("EXEAT_SOCKET");
    }
}
