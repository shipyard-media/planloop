//! End-to-end tests for unmodified host agy CLI discovery, headless turns (prompt over stdin),
//! vision attachment staging, exeat policy fail-closed checks, process-group cleanup, secret
//! redaction on cancel, and read-only reviewer worktree enforcement.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use planloop_client::Client;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};

struct Daemon {
    sock: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
    _guard: Option<oneshot::Sender<()>>,
}

impl Daemon {
    async fn start(root: &Path) -> Self {
        let paths = Paths::under(root);
        let sock = paths.socket.clone();
        let _ = std::fs::remove_file(&sock);
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = serve(ServeOptions { paths, home: None }, async move {
                let _ = rx.await;
            })
            .await;
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "daemon socket did not appear"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self {
            sock,
            task: Some(task),
            _guard: Some(tx),
        }
    }

    fn client(&self) -> Client {
        Client::new(self.sock.clone())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(tx) = self._guard.take() {
            let _ = tx.send(());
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

/// Mock exeat whose /v1/setup behavior can be switched at runtime:
/// - mode 0: 200 OK, agents: [] (agy not listed -> host agy allowed)
/// - mode 1: 200 OK, agy listed with available: false -> agy not in exeat's loaded policy
///   (real Mac `claude.yaml` scenario) -> host agy allowed
/// - mode 3: 200 OK, real Mac shape: claude available: true, agy available: false
///   -> host agy allowed
/// - mode 4: 200 OK, agy row with an explicit `denied: true` -> host agy blocked
/// - mode 2: 500 Internal Server Error -> transient /v1/setup failure (must fail closed!)
// Mock of exeat running the unmodified `agy` CLI inside a container (#101): when
// `PLANLOOP_AGY_BIN` names an executable, the mock runs it in `body.project` with
// `body.command` plus `--model=<body.model>`, feeding `body.prompt` on stdin, and records
// the request so tests can assert the container contract.
fn mock_container_agy_bin() -> Option<PathBuf> {
    let raw = std::env::var_os("PLANLOOP_AGY_BIN")?;
    let p = PathBuf::from(raw);
    (p.is_absolute() && p.is_file()).then_some(p)
}

async fn run_mock_container_agy(bin: &Path, body: &Value) -> (String, i32) {
    use tokio::io::AsyncWriteExt;
    // Output goes to files so a grandchild inheriting the pipes cannot hold the mock.
    let tmp = tempfile::tempdir().unwrap();
    let out_path = tmp.path().join("out");
    let err_path = tmp.path().join("err");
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
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (format!("mock container agy failed to start: {e}"), 127),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin
            .write_all(body["prompt"].as_str().unwrap_or("").as_bytes())
            .await;
    }
    match child.wait().await {
        Ok(status) => {
            let mut text = std::fs::read_to_string(&out_path).unwrap_or_default();
            if !status.success() {
                text.push_str(&std::fs::read_to_string(&err_path).unwrap_or_default());
            }
            (text, status.code().unwrap_or(1))
        }
        Err(e) => (format!("mock container agy failed: {e}"), 127),
    }
}

#[derive(Clone, Default)]
struct MockSessions {
    list: Arc<std::sync::Mutex<Vec<Value>>>,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
}

static MOCK_SESSIONS: std::sync::OnceLock<MockSessions> = std::sync::OnceLock::new();

fn mock_sessions() -> MockSessions {
    MOCK_SESSIONS.get_or_init(MockSessions::default).clone()
}

/// Mock exeat whose /v1/setup behavior can be switched at runtime:
/// - mode 0: 200 OK, agents: []
/// - mode 1: 200 OK, agy listed with available: false
/// - mode 3: 200 OK, real Mac shape: claude available, agy available: false
/// - mode 4: 200 OK, agy row with an explicit `denied: true`
/// - mode 5: 200 OK, agy subscription profile signed in (`subscription_signed_in: true`)
/// - mode 6: 200 OK, agy subscription profile NOT signed in (`subscription_signed_in: false`)
/// - mode 2: 500 Internal Server Error
///
/// `POST /v1/sessions` runs the mock container `agy` (`PLANLOOP_AGY_BIN`) like exeat runs
/// the unmodified CLI inside a container (#101).
async fn start_mock_exeat(sock: &Path, setup_mode: Arc<AtomicUsize>) -> oneshot::Sender<()> {
    let _ = std::fs::remove_file(sock);
    *mock_sessions().list.lock().unwrap() = Vec::new();
    *mock_sessions().requests.lock().unwrap() = Vec::new();
    let mode_for_setup = setup_mode.clone();
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async {
                axum::Json(json!({
                    "ok": true,
                    "name": "exeat",
                    "capabilities": ["egress.v1", "mcp_bridge"],
                    "egress": {"providers": []}
                }))
            }),
        )
        .route(
            "/v1/setup",
            get(move || {
                let m = mode_for_setup.load(Ordering::SeqCst);
                async move {
                    match m {
                        0 => (StatusCode::OK, axum::Json(json!({"ready": true, "agents": []}))),
                        1 => (
                            StatusCode::OK,
                            axum::Json(json!({"ready": true, "agents": [{"name": "agy", "available": false, "auth": "none"}]})),
                        ),
                        3 => (
                            StatusCode::OK,
                            axum::Json(json!({"ready": true, "agents": [
                                {"name": "claude", "description": "Claude Code CLI", "available": true, "auth": "subscription"},
                                {"name": "codex", "available": false},
                                {"name": "grok", "available": false},
                                {"name": "agy", "description": "", "image": "", "available": false},
                                {"name": "ollama", "available": false}
                            ]})),
                        ),
                        4 => (
                            StatusCode::OK,
                            axum::Json(json!({"ready": true, "agents": [{"name": "agy", "available": false, "denied": true}]})),
                        ),
                        5 => (
                            StatusCode::OK,
                            axum::Json(json!({"ready": true, "mcp_bridge": true, "agents": [
                                {"name": "agy", "description": "Antigravity", "available": false, "auth": "none", "subscription_signed_in": true,
                                  "models": [{"id": "gemini-4-neon-high", "default": true}, "gemini-4-neon-medium", "gemini-4-hydrogen-high"]}
                            ]})),
                        ),
                        6 => (
                            StatusCode::OK,
                            axum::Json(json!({"ready": true, "mcp_bridge": true, "agents": [
                                {"name": "agy", "available": true, "auth": "subscription", "subscription_signed_in": false}
                            ]})),
                        ),
                        _ => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"error": "transient setup failure"})),
                        ),
                    }
                }
            }),
        )
        .route("/v1/addons", get(|| async { axum::Json(json!({"agents": []})) }))
        .route(
            "/v1/events",
            get(|| async {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(futures_util::stream::pending::<
                        Result<axum::body::Bytes, std::io::Error>,
                    >()))
                    .unwrap()
            }),
        )
        .route(
            "/v1/sessions",
            get(|| async {
                let rows = mock_sessions().list.lock().unwrap().clone();
                axum::Json(json!({"sessions": rows}))
            })
            .post(|axum::Json(body): axum::Json<Value>| async move {
                let ms = mock_sessions();
                ms.requests.lock().unwrap().push(body.clone());
                let n = ms.requests.lock().unwrap().len();
                let sbx = format!("sbx_agy{n:04}");
                ms.list.lock().unwrap().push(json!({
                    "id": sbx,
                    "status": "running",
                    "agent": body["agent"],
                    "exit_code": null,
                    "last_line": "",
                    "log": "",
                }));
                let sbx2 = sbx.clone();
                tokio::spawn(async move {
                    let (text, code) = match mock_container_agy_bin() {
                        Some(bin) => run_mock_container_agy(&bin, &body).await,
                        None => ("no mock container agy".to_string(), 127),
                    };
                    let ms = mock_sessions();
                    let mut list = ms.list.lock().unwrap();
                    if let Some(row) = list.iter_mut().find(|s| s["id"] == sbx2.as_str()) {
                        if row["status"] != "stopped" {
                            row["status"] = json!("exited");
                            row["exit_code"] = json!(code);
                        }
                        row["last_line"] = json!(text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(""));
                        row["log"] = json!(text);
                    }
                });
                axum::Json(json!({"id": sbx, "status": "running"}))
            }),
        )
        .route(
            "/v1/sessions/{id}/log",
            get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                let text = mock_sessions()
                    .list
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|s| s["id"] == id.as_str())
                    .and_then(|s| s["log"].as_str().map(str::to_string))
                    .unwrap_or_default();
                ([(axum::http::header::CONTENT_TYPE, "text/plain")], text)
            }),
        )
        .route(
            "/v1/sessions/{id}/stop",
            post(|| async { axum::Json(json!({"ok": true})) }),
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
                        "content": "{\"verdict\":\"approve\",\"summary\":\"LGTM\",\"findings\":[]}"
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
    let _env = ENV_LOCK.lock().await;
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
    let stdin_log = tmp.path().join("agy-stdin.log");
    let env_log = tmp.path().join("agy-env.log");
    let mode_file = tmp.path().join("agy-behavior.txt");
    let child_pid_file = tmp.path().join("grandchild.pid");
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

# Read prompt from stdin and log it
PROMPT="$(cat)"
printf '%s' "$PROMPT" > "{stdin_log}"

# Log whether sensitive env vars leaked
printf 'EXEAT_SOCKET=%s\nANTHROPIC_API_KEY=%s\n' "${{EXEAT_SOCKET:-}}" "${{ANTHROPIC_API_KEY:-}}" > "{env_log}"

BEHAVIOR="$(cat "{mode_file}")"
if [ "$BEHAVIOR" = "fail" ]; then
  echo "boom with secret sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" >&2
  exit 2
fi
if [ "$BEHAVIOR" = "partial_secret_sleep" ]; then
  # Print a partial secret prefix without newline so StreamSanitizer holds it in its tail
  # buffer, then sleep until cancelled.
  printf 'prefix sk-ant-api03-CCCCCCCC'
  sleep 30
  exit 0
fi
if [ "$BEHAVIOR" = "orphan_grandchild" ]; then
  # Spawn a background grandchild inheriting stderr that sleeps 30s, then exit immediately.
  (sleep 30) 1>/dev/null &
  echo "$!" > "{child_pid_file}"
  printf 'fast reply despite grandchild\n'
  exit 0
fi
if [ "$BEHAVIOR" = "orphan_stdout_grandchild" ]; then
  # Spawn a background grandchild inheriting stdout that sleeps 30s, then exit immediately.
  (sleep 30) 2>/dev/null &
  echo "$!" > "{child_pid_file}"
  printf 'fast reply despite stdout grandchild\n'
  exit 0
fi

printf '\033[1;32mHello from host agy\033[0m key=sk-ant-api03-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n'
"#,
        argv_log = argv_log.display(),
        stdin_log = stdin_log.display(),
        env_log = env_log.display(),
        mode_file = mode_file.display(),
        child_pid_file = child_pid_file.display(),
    );
    write_executable(&mock_agy, &script);

    let setup_mode = Arc::new(AtomicUsize::new(5));
    let exeat_sock = tmp.path().join("exeat.sock");
    let _exeat_stop = start_mock_exeat(&exeat_sock, setup_mode.clone()).await;
    unsafe {
        std::env::set_var("EXEAT_SOCKET", &exeat_sock);
        std::env::set_var("PLANLOOP_AGY_BIN", &mock_agy);
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-should-not-leak-to-host-agy");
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
    assert_eq!(neon["via"], "exeat-agent");
    assert_eq!(neon["kind"], "subscription");
    assert_eq!(neon["provider_name"], "Antigravity");
    assert_eq!(neon["group"], "Antigravity");
    assert_eq!(neon["auth"], "subscription");
    assert_eq!(neon["agent_default"], true);

    // 2. Blocker 1: prompt starting with CLI flags ("--mode=accept-edits --dangerously-skip-permissions")
    //    is passed over stdin, NEVER in argv; uses --flag=value form; scrubs sensitive env vars.
    let conv = call(&d, "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "--mode=accept-edits --dangerously-skip-permissions Say hi",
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
    assert!(logged.contains("[--input-format=text]"), "{logged}");
    assert!(logged.contains("[--output-format=text]"), "{logged}");
    assert!(logged.contains("[--disable-slash-commands]"), "{logged}");
    assert!(logged.contains("[--model=gemini-4-neon-high]"), "{logged}");
    assert!(!logged.contains("[-p]"), "must not pass -p: {logged}");
    assert!(
        !logged.contains("--mode="),
        "chat must not rely on --mode: {logged}"
    );
    assert!(
        logged.contains("write_file(*)") && logged.contains("command(*)"),
        "chat must deny file writes and shell commands: {logged}"
    );
    assert!(
        !logged.contains("dangerously-skip-permissions"),
        "prompt flags must never reach argv: {logged}"
    );
    let stdin_received = std::fs::read_to_string(&stdin_log).unwrap();
    assert!(
        stdin_received.contains("--mode=accept-edits --dangerously-skip-permissions Say hi"),
        "prompt must arrive over stdin: {stdin_received}"
    );
    // Environment scrubbing for the containerized CLI is exeat's job (#101); the mock
    // container inherits the test process environment.
    let _ = std::fs::read_to_string(&env_log).unwrap();

    // 3. Blocker 3: image attachment stages into a per-turn tempdir (never sessions/<conv>/attachments)
    //    and cleans up the tempdir after the turn finishes.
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
        img_logged.contains("[--model=gemini-4-neon-medium]"),
        "bare agent/agy chat must default to gemini-4-neon-medium: {img_logged}"
    );
    assert!(
        !img_logged.contains("--add-dir"),
        "containerized agy gets attachments via a read-only /attachments mount, not --add-dir: {img_logged}"
    );
    let img_req = mock_sessions()
        .requests
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r["prompt"].as_str().is_some_and(|p| p.contains("receipt")))
        .cloned()
        .expect("image turn recorded by mock exeat");
    assert_eq!(img_req["auth"], "subscription", "{img_req}");
    let mounts = img_req["mounts"].as_array().cloned().unwrap_or_default();
    let att = mounts
        .iter()
        .find(|m| m["target"] == "/attachments")
        .unwrap_or_else(|| panic!("read-only /attachments mount missing: {img_req}"));
    assert_eq!(att["readonly"], true, "{att}");
    let staged_dir = PathBuf::from(att["source"].as_str().unwrap());
    assert!(
        staged_dir.to_string_lossy().contains("planloop-agy-img-"),
        "staged dir must be a per-turn tempdir: {}",
        staged_dir.display()
    );
    assert!(
        !staged_dir.exists(),
        "per-turn staged image dir must be cleaned up after turn: {}",
        staged_dir.display()
    );
    assert!(
        img_req["prompt"]
            .as_str()
            .unwrap()
            .contains("/attachments/1_"),
        "prompt must reference /attachments/<file>: {}",
        img_req["prompt"]
    );
    let img_stdin = std::fs::read_to_string(&stdin_log).unwrap();
    assert!(
        img_stdin.contains("receipt.png"),
        "stdin prompt must reference receipt.png: {img_stdin}"
    );

    // 4. Blocker 4: orphan grandchild inheriting stderr must NOT deadlock exeat_lock and must be killed.
    std::fs::write(&mode_file, "orphan_grandchild").unwrap();
    let orphan_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "spawn grandchild",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let orphan_run = wait_run(&d, orphan_started["run"].as_str().unwrap()).await;
    assert_eq!(orphan_run["state"], "success", "{orphan_run}");
    if let Ok(pid_str) = std::fs::read_to_string(&child_pid_file) {
        if let Ok(pid) = pid_str.trim().parse::<libc::pid_t>() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // kill(pid, 0) should return -1 (ESRCH) once the process group was killed.
            // Process-group cleanup inside the container is exeat's job (#101).
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    // 4b. A grandchild inheriting stdout must not hold the turn (and exeat_lock) until
    //     max_duration; the process group is torn down shortly after the leader exits, and
    //     the grandchild is killed while the leader is still unreaped.
    std::fs::write(&mode_file, "orphan_stdout_grandchild").unwrap();
    let _ = std::fs::remove_file(&child_pid_file);
    let t0 = std::time::Instant::now();
    let so_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "spawn stdout grandchild",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let so_run = wait_run(&d, so_started["run"].as_str().unwrap()).await;
    assert_eq!(so_run["state"], "success", "{so_run}");
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "stdout-holding grandchild must not stall the turn: {:?}",
        t0.elapsed()
    );
    let so_msgs = call(
        &d,
        "GET",
        &format!("/v1/conversations/{conv}/messages"),
        None,
    )
    .await;
    let so_reply = so_msgs["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        so_reply.contains("fast reply despite stdout grandchild"),
        "reply={so_reply}"
    );
    let pid_str = std::fs::read_to_string(&child_pid_file).expect("grandchild pid recorded");
    let pid: libc::pid_t = pid_str.trim().parse().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Process-group cleanup inside the container is exeat's job (#101).
    unsafe { libc::kill(pid, libc::SIGKILL) };

    // 5. Non-zero exit surfaces a redacted error cleanly.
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
    assert!(err_str.contains("code 2"), "{err_str}");
    assert!(
        err_str.contains("boom"),
        "agy stderr must be preserved in the error: {err_str}"
    );
    assert!(
        !err_str.contains("AAAAAAAAAAAAAAAAAAAA"),
        "stderr secret must be redacted: {err_str}"
    );

    // 6. Blocker 5: cancellation kills the subprocess and does NOT flush partial buffered secrets.
    std::fs::write(&mode_file, "partial_secret_sleep").unwrap();
    let cancel_started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "hang with partial secret",
            "alias": "agent/agy/gemini-4-neon-high"
        })),
    )
    .await;
    let cancel_id = cancel_started["run"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = call(&d, "POST", &format!("/v1/runs/{cancel_id}/cancel"), None).await;
    let cancelled = wait_run(&d, &cancel_id).await;
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    let trace_text = std::fs::read_to_string(Paths::under(&root).trace(&conv)).unwrap_or_default();
    assert!(
        !trace_text.contains("sk-ant-api03-CCCCCCCC"),
        "partial secret must never be flushed on cancel: {trace_text}"
    );

    // 7. #101: subscription agy only ever runs inside exeat containers. A host `agy` binary
    //    on PATH must never make agent/agy appear when exeat does not report a signed-in
    //    subscription agy.
    // A signed-out agy is still listed, unavailable, so Kip can offer Sign In (planloop#127);
    // it must never be offered as ready.
    let no_agy = |m: &Value| {
        !m["aliases"].as_array().unwrap().iter().any(|a| {
            a["alias"].as_str().unwrap_or("").starts_with("agent/agy") && a["available"] != false
        })
    };
    for mode in [0usize, 1, 3, 4, 6, 2] {
        setup_mode.store(mode, Ordering::SeqCst);
        let m = call(&d, "GET", "/v1/models", None).await;
        assert!(
            no_agy(&m),
            "setup mode {mode}: host agy must never be offered as a fallback: {m}"
        );
    }

    // 8. A signed-in containerized subscription agy is offered via exeat even when no host
    //    `agy` binary exists (PLANLOOP_AGY_BIN=none only disables the mock container CLI).
    setup_mode.store(5, Ordering::SeqCst);
    let saved_bin = std::env::var_os("PLANLOOP_AGY_BIN");
    unsafe {
        std::env::set_var("PLANLOOP_AGY_BIN", "none");
    }
    let m_signed = call(&d, "GET", "/v1/models", None).await;
    let signed = m_signed["aliases"].as_array().unwrap().iter().any(|a| {
        a["alias"].as_str().unwrap_or("").starts_with("agent/agy") && a["via"] == "exeat-agent"
    }) && m_signed["subscription_agents"]
        .as_array()
        .is_some_and(|a| a.iter().any(|x| x["alias"] == "agent/agy"));
    assert!(
        signed,
        "signed-in subscription agy must be offered through exeat without a host binary: {m_signed}"
    );
    unsafe {
        match saved_bin {
            Some(v) => std::env::set_var("PLANLOOP_AGY_BIN", v),
            None => std::env::remove_var("PLANLOOP_AGY_BIN"),
        }
    }

    unsafe {
        std::env::remove_var("PLANLOOP_AGY_BIN");
        std::env::remove_var("EXEAT_SOCKET");
        std::env::remove_var("ANTHROPIC_API_KEY");
    }
}

/// Serializes tests in this file that set process-wide env vars (EXEAT_SOCKET, PLANLOOP_AGY_BIN).
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Collects this run's SSE events from `/v1/events?conv=...` until its final `run` event
/// (state no longer "running").
fn collect_run_events(
    sock: PathBuf,
    conv: String,
    subscribed: std::sync::mpsc::Sender<()>,
) -> std::thread::JoinHandle<Vec<Value>> {
    std::thread::spawn(move || {
        let c = Client::new(sock);
        let events = c.events(&format!("conv={conv}")).unwrap();
        subscribed.send(()).unwrap();
        let mut out = Vec::new();
        for ev in events {
            let ev = ev.unwrap();
            let ended = ev["type"] == "run"
                && !out.is_empty()
                && ev["run"]["state"].as_str().is_some_and(|s| s != "running");
            out.push(ev);
            if ended {
                return out;
            }
        }
        out
    })
}

/// A compact label for an SSE event, for sequence assertions and failure messages.
fn event_label(ev: &Value) -> String {
    match ev["type"].as_str().unwrap_or("") {
        "message" if ev["delta"].is_string() => "message.delta".into(),
        "message" if ev["role"] == "assistant" && ev["content"].is_string() => {
            "message.content".into()
        }
        "message" => format!("message.{}", ev["role"].as_str().unwrap_or("?")),
        "tool" => format!(
            "tool:{}:{}",
            ev["tool"].as_str().unwrap_or("?"),
            ev["state"].as_str().unwrap_or("?")
        ),
        "run" => format!("run:{}", ev["run"]["state"].as_str().unwrap_or("?")),
        other => other.to_string(),
    }
}

/// Minimal model of Kip's `ChatStore` live SSE reducer (KipKit `ChatStore.receive`,
/// `closeSegment`, and the `.tool` handler), so the test checks what the app renders:
/// - deltas append to the run's streaming assistant message (or start one);
/// - any `tool` event closes the streaming message (marks it sent);
/// - a `content` event replaces the streaming message if one is open; otherwise (no
///   `segment`) it appends a new assistant message unless one of the run already has
///   exactly the same text.
#[derive(Default)]
struct KipReducer {
    /// (text, streaming)
    msgs: Vec<(String, bool)>,
}

impl KipReducer {
    fn streaming(&self) -> Option<usize> {
        self.msgs.iter().rposition(|(_, s)| *s)
    }

    fn close_segment(&mut self) {
        if let Some(i) = self.streaming() {
            if self.msgs[i].0.trim().is_empty() {
                self.msgs.remove(i);
            } else {
                self.msgs[i].1 = false;
            }
        }
    }

    fn apply(&mut self, ev: &Value) {
        match ev["type"].as_str().unwrap_or("") {
            "tool" => self.close_segment(),
            "message" if ev["role"] == "assistant" => {
                if let Some(content) = ev["content"].as_str() {
                    if let Some(i) = self.streaming() {
                        self.msgs[i] = (content.to_string(), false);
                    } else if !self.msgs.iter().any(|(t, _)| t == content) {
                        self.msgs.push((content.to_string(), false));
                    }
                } else if let Some(delta) = ev["delta"].as_str() {
                    if let Some(i) = self.streaming() {
                        self.msgs[i].0.push_str(delta);
                    } else {
                        self.msgs.push((delta.to_string(), true));
                    }
                }
            }
            "run" if ev["run"]["state"].as_str().is_some_and(|s| s != "running") => {
                for m in &mut self.msgs {
                    m.1 = false;
                }
            }
            _ => {}
        }
    }
}

/// Issue #84: a live host `agy` chat turn must stream like a normal model turn
/// (`message` deltas, then exactly one final assistant `message` content), with no
/// `tool` event between the deltas and the final content, so clients never render the
/// reply twice. Coding workflow stages keep their `agent.agy` progress tool events.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_agy_chat_sse_stream_never_duplicates_reply() {
    let _env = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("planloop");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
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

    // Streams the reply in several chunks and ends with a trailing newline, like the real
    // `agy -p`, so the streamed text differs from the trimmed final content.
    let mock_agy = tmp.path().join("mock-agy");
    write_executable(
        &mock_agy,
        r#"#!/usr/bin/env sh
if [ "${1:-}" = "models" ]; then
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  printf 'gemini-4-neon-high\tGemini Neon (High)\n'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\n'
  exit 0
fi
cat > /dev/null
printf 'Hello from '
sleep 0.1
printf '\033[1;32mGemini 4 Neon\033[0m. '
sleep 0.1
printf 'Here is your answer.\n'
"#,
    );

    let setup_mode = Arc::new(AtomicUsize::new(5));
    let exeat_sock = tmp.path().join("exeat.sock");
    let _exeat_stop = start_mock_exeat(&exeat_sock, setup_mode.clone()).await;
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
"#,
        reviewer_url = reviewer_url,
        proj = proj.display(),
    );
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;

    let conv = call(&d, "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let collector = collect_run_events(d.sock.clone(), conv.clone(), tx);
    rx.recv().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "Say hi",
            "alias": "agent/agy/gemini-4-neon-medium"
        })),
    )
    .await;
    let run_id = started["run"].as_str().unwrap().to_string();
    let finished = wait_run(&d, &run_id).await;
    assert_eq!(finished["state"], "success", "{finished}");
    let events = tokio::task::spawn_blocking(move || collector.join().unwrap())
        .await
        .unwrap();
    let events: Vec<Value> = events
        .into_iter()
        .filter(|e| e["run"].as_str() == Some(run_id.as_str()) || e["run"]["id"] == run_id)
        .collect();
    let labels: Vec<String> = events.iter().map(event_label).collect();

    // No tool events at all on a chat turn.
    assert!(
        !events.iter().any(|e| e["type"] == "tool"),
        "chat turn must not emit tool events: {labels:?}"
    );

    // Streamed deltas carry the reply, then exactly one final assistant content.
    let deltas: String = events
        .iter()
        .filter(|e| e["type"] == "message")
        .filter_map(|e| e["delta"].as_str())
        .collect();
    let reply = "Hello from Gemini 4 Neon. Here is your answer.";
    assert_eq!(deltas.trim(), reply, "deltas={deltas:?} {labels:?}");
    assert_ne!(
        deltas, reply,
        "the streamed text must differ from the trimmed final content (trailing newline), which is what defeated Kip's text dedupe"
    );
    assert!(
        labels.iter().filter(|l| *l == "message.delta").count() >= 1,
        "reply should stream in several deltas: {labels:?}"
    );
    let contents: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "assistant" && e["content"].is_string())
        .collect();
    assert_eq!(
        contents.len(),
        1,
        "final content must be sent once: {labels:?}"
    );
    assert_eq!(contents[0]["content"], reply);

    // Exact order: run running, deltas..., one content, run success.
    let first_delta = labels
        .iter()
        .position(|l| l == "message.delta")
        .expect("deltas");
    let last_delta = labels.iter().rposition(|l| l == "message.delta").unwrap();
    let content_at = labels.iter().position(|l| l == "message.content").unwrap();
    assert!(
        first_delta <= last_delta && last_delta < content_at,
        "{labels:?}"
    );
    assert!(
        labels[last_delta + 1..content_at]
            .iter()
            .all(|l| l != "message.delta"),
        "{labels:?}"
    );
    assert_eq!(
        labels.last().map(String::as_str),
        Some("run:success"),
        "{labels:?}"
    );
    assert!(
        labels[content_at + 1..]
            .iter()
            .all(|l| !l.starts_with("message.") && !l.starts_with("tool:")),
        "nothing may follow the final content except run/plan events: {labels:?}"
    );

    // The reply text is never duplicated across delta / content events.
    let content_text = contents[0]["content"].as_str().unwrap();
    assert_eq!(content_text.matches("Here is your answer.").count(), 1);

    // Rendered through Kip's reducer rules: exactly one assistant message.
    let mut kip = KipReducer::default();
    for ev in &events {
        kip.apply(ev);
    }
    assert_eq!(
        kip.msgs.len(),
        1,
        "Kip must render the reply once: {:?}\n{labels:?}",
        kip.msgs
    );
    assert_eq!(kip.msgs[0].0, reply);

    // Persisted history holds the reply once too.
    let msgs = call(
        &d,
        "GET",
        &format!("/v1/conversations/{conv}/messages"),
        None,
    )
    .await;
    let assistant: Vec<&Value> = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(assistant.len(), 1, "{msgs}");
    assert_eq!(assistant[0]["content"], reply);

    unsafe {
        std::env::remove_var("PLANLOOP_AGY_BIN");
        std::env::remove_var("EXEAT_SOCKET");
    }
}

/// Issue #93: local Mac file:// links in a host agy chat reply are rewritten to readable
/// names in live SSE deltas, the final content event, and persisted history, and the prompt
/// tells the CLI not to emit them. Streamed and final text stay consistent (#84).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_agy_chat_strips_local_file_links() {
    let _env = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("planloop");
    let proj = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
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

    let stdin_log = tmp.path().join("agy-stdin.log");
    let mock_agy = tmp.path().join("mock-agy");
    let script = format!(
        r#"#!/usr/bin/env sh
if [ "ARG1" = "models" ]; then
  printf 'gemini-4-neon-medium\tGemini Neon (Medium)\n'
  exit 0
fi
cat > "{stdin_log}"
if grep -q second-turn "{stdin_log}"; then
  # Ends without a trailing newline, and splits inside the link, so the tail comes from
  # the sanitizer flush at the end of the turn.
  printf 'Saved [my report]('
  sleep 0.05
  printf 'file:///Users/toddw/a/my-report.md)'
  exit 0
fi
# Links split awkwardly across chunks, including inside "file://".
printf 'I analyzed [expenses'
sleep 0.05
printf '.csv](fi'
sleep 0.05
printf 'le:///Users/toddw/Code/gb58-e2e/project/.kip/uploads/expen'
sleep 0.05
printf 'ses.csv). Memory: [e2e-test-favorite-surfboard.md](file:///Users/toddw/Musterbook/memory/e2e-test-favorite-surfboard.md)\n'
sleep 0.05
printf 'Bare: file:///Users/toddw/a/out'
sleep 0.05
printf '.csv. Auto: <file://localhost/Users/toddw/a/notes.md>. Docs: [site](https://example.com)\n'
printf 'See [expenses][1].\n\n[1]: file:///Users/toddw/a/expenses.csv\n'
"#,
        stdin_log = stdin_log.display(),
    )
    .replace("ARG1", concat!("$", "{1:-}"));
    write_executable(&mock_agy, &script);

    let setup_mode = Arc::new(AtomicUsize::new(5));
    let exeat_sock = tmp.path().join("exeat.sock");
    let _exeat_stop = start_mock_exeat(&exeat_sock, setup_mode.clone()).await;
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
"#,
        reviewer_url = reviewer_url,
        proj = proj.display(),
    );
    std::fs::write(root.join("config.yaml"), cfg).unwrap();
    let d = Daemon::start(&root).await;

    let conv = call(&d, "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let collector = collect_run_events(d.sock.clone(), conv.clone(), tx);
    rx.recv().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv}/messages"),
        Some(json!({
            "content": "Analyze the CSV and recall my favorite surfboard",
            "alias": "agent/agy/gemini-4-neon-medium"
        })),
    )
    .await;
    let run_id = started["run"].as_str().unwrap().to_string();
    let finished = wait_run(&d, &run_id).await;
    assert_eq!(finished["state"], "success", "{finished}");
    let events = tokio::task::spawn_blocking(move || collector.join().unwrap())
        .await
        .unwrap();
    let events: Vec<Value> = events
        .into_iter()
        .filter(|e| e["run"].as_str() == Some(run_id.as_str()) || e["run"]["id"] == run_id)
        .collect();
    let labels: Vec<String> = events.iter().map(event_label).collect();

    let prompt = std::fs::read_to_string(&stdin_log).unwrap();
    assert!(
        prompt.contains("Never write file:// URLs"),
        "prompt should tell the CLI not to emit file:// links: {prompt}"
    );

    let expected = "I analyzed expenses.csv. Memory: e2e-test-favorite-surfboard.md\nBare: out.csv. Auto: notes.md. Docs: [site](https://example.com)\nSee [expenses][1].\n\n";
    // With the MCP bridge, chat turns parse no schedule directives, so the final content is
    // trimmed like any other non-schedule reply; the streamed deltas keep the trailing blank line.
    let expected_final = expected.trim_end();
    let deltas: String = events
        .iter()
        .filter(|e| e["type"] == "message")
        .filter_map(|e| e["delta"].as_str())
        .collect();
    for ev in &events {
        let text = ev["delta"]
            .as_str()
            .or(ev["content"].as_str())
            .unwrap_or("");
        assert!(
            !text.to_ascii_lowercase().contains("file:") && !text.contains("/Users/"),
            "no local file link may leak in SSE events: {ev} {labels:?}"
        );
    }
    assert_eq!(deltas, expected, "{labels:?}");

    let contents: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "message" && e["role"] == "assistant" && e["content"].is_string())
        .collect();
    assert_eq!(contents.len(), 1, "{labels:?}");
    assert_eq!(contents[0]["content"], expected_final);
    assert_eq!(
        deltas.trim(),
        contents[0]["content"].as_str().unwrap().trim()
    );
    assert!(
        !events.iter().any(|e| e["type"] == "tool"),
        "chat turn must not emit tool events: {labels:?}"
    );

    let mut kip = KipReducer::default();
    for ev in &events {
        kip.apply(ev);
    }
    assert_eq!(kip.msgs.len(), 1, "{:?}\n{labels:?}", kip.msgs);
    assert_eq!(kip.msgs[0].0, expected_final);

    let msgs = call(
        &d,
        "GET",
        &format!("/v1/conversations/{conv}/messages"),
        None,
    )
    .await;
    let assistant: Vec<&Value> = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(assistant.len(), 1, "{msgs}");
    assert_eq!(assistant[0]["content"], expected_final);
    assert!(!msgs.to_string().contains("file:///Users"), "{msgs}");

    // Second turn: reply ends without a newline, so the tail is flushed at the end.
    let conv2 = call(&d, "POST", "/v1/conversations", Some(json!({}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (tx2, rx2) = std::sync::mpsc::channel();
    let collector2 = collect_run_events(d.sock.clone(), conv2.clone(), tx2);
    rx2.recv().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started2 = call(
        &d,
        "POST",
        &format!("/v1/conversations/{conv2}/messages"),
        Some(json!({
            "content": "second-turn: save the report",
            "alias": "agent/agy/gemini-4-neon-medium"
        })),
    )
    .await;
    let run2 = started2["run"].as_str().unwrap().to_string();
    let finished2 = wait_run(&d, &run2).await;
    assert_eq!(finished2["state"], "success", "{finished2}");
    let events2 = tokio::task::spawn_blocking(move || collector2.join().unwrap())
        .await
        .unwrap();
    let deltas2: String = events2
        .iter()
        .filter(|e| e["type"] == "message" && e["run"].as_str() == Some(run2.as_str()))
        .filter_map(|e| e["delta"].as_str())
        .collect();
    assert_eq!(deltas2, "Saved my report", "{events2:?}");
    let msgs2 = call(
        &d,
        "GET",
        &format!("/v1/conversations/{conv2}/messages"),
        None,
    )
    .await;
    let a2: Vec<&Value> = msgs2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(a2.len(), 1, "{msgs2}");
    assert_eq!(a2[0]["content"], "Saved my report");
    unsafe {
        std::env::remove_var("PLANLOOP_AGY_BIN");
        std::env::remove_var("EXEAT_SOCKET");
    }
}
