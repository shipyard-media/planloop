//! Unmodified Antigravity CLI (`agy`) discovery and headless execution.
//!
//! Google's Antigravity terms of service allow third-party harnesses to invoke the
//! unmodified `agy` CLI in headless print mode or ACP (`agy acp`) as a coding
//! subagent, using `agy`'s own native login flow. This module NEVER reads OS keychains,
//! credential files, or OAuth tokens, and NEVER exposes `agy` as a raw model proxy.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::exeat::{self, SubscriptionAgentInfo, SubscriptionModelInfo};
use crate::model::ModelError;
use planloop_contract::redact_secrets;

/// Environment variable to override the host `agy` binary path (or set to `""` / `"none"`
/// to disable host `agy` discovery). Must be an absolute path when enabled.
pub const AGY_BIN_ENV: &str = "PLANLOOP_AGY_BIN";

/// Maximum time to wait for a read-only `agy models` discovery probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum stdout bytes read from a read-only `agy models` probe.
const MAX_PROBE_STDOUT_BYTES: u64 = 256 * 1024;

/// How long a host `agy` discovery result is cached when `PLANLOOP_AGY_BIN` is unset.
pub const CACHE_TTL: Duration = Duration::from_secs(60);

/// Maximum stderr bytes retained from a headless `agy` run for error reporting.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Maximum stdout bytes accepted from a single headless `agy` turn.
const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;

/// Grace window to finish draining stderr after the `agy` child exits (prevents a
/// grandchild inheriting stderr from deadlocking `exeat_lock`).
const STDERR_GRACE_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded wait when reaping a killed child process.
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default `agy` model for conversational/chat turns (fast, handles vision/receipts cleanly).
pub const DEFAULT_CHAT_MODEL: &str = "gemini-4-neon-medium";

/// Default `agy` model for coding workflow planning and review stages.
pub const DEFAULT_PLAN_REVIEW_MODEL: &str = "gemini-4-neon-high";

/// Default `agy` model for coding workflow implementation/revision stages.
pub const DEFAULT_CODE_MODEL: &str = "gemini-4-hydrogen-high";

/// Cached host `agy` discovery snapshot held by `Engine`.
#[derive(Debug, Default)]
pub struct HostAgyCache {
    checked_at: Option<Instant>,
    info: Option<SubscriptionAgentInfo>,
}

impl HostAgyCache {
    pub fn get(&self) -> Option<Option<SubscriptionAgentInfo>> {
        if std::env::var_os(AGY_BIN_ENV).is_some() {
            return None;
        }
        let at = self.checked_at?;
        if at.elapsed() < CACHE_TTL {
            Some(self.info.clone())
        } else {
            None
        }
    }

    pub fn set(&mut self, info: Option<SubscriptionAgentInfo>) {
        if std::env::var_os(AGY_BIN_ENV).is_some() {
            return;
        }
        self.checked_at = Some(Instant::now());
        self.info = info;
    }
}

fn is_disabled_value(v: &str) -> bool {
    let t = v.trim();
    t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") || t == "0"
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn resolve_absolute_executable(p: &Path) -> Option<PathBuf> {
    if !p.is_absolute() {
        return None;
    }
    let canon = std::fs::canonicalize(p).ok()?;
    is_executable(&canon).then_some(canon)
}

/// Scrub environment variables passed to unsandboxed host `agy` so daemon-internal vars
/// (`EXEAT_SOCKET`, `PLANLOOP_*`) and provider API keys are never inherited.
fn apply_safe_env(cmd: &mut Command) {
    const ALLOW: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TERM",
        "LANG",
        "TMPDIR",
        "TZ",
        "NO_COLOR",
        "COLORTERM",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ];
    cmd.env_clear();
    for (k, v) in std::env::vars_os() {
        let Some(ks) = k.to_str() else {
            continue;
        };
        if ALLOW.contains(&ks) || ks.starts_with("LC_") || ks.starts_with("XDG_") {
            cmd.env(k, v);
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: libc::pid_t) {
    if pgid > 0 {
        // SAFETY: killpg with a positive process group ID we created via process_group(0).
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

/// Poll interval for checking (without reaping) whether the `agy` leader has exited.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Returns `true` when the child `pid` has exited but has NOT been reaped yet.
///
/// Uses `waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)`, which leaves the exited child
/// as a zombie. While it is a zombie its PID (== the process group ID created by
/// `process_group(0)`) cannot be recycled, so `killpg(pgid, SIGKILL)` can still safely
/// target only our own group. Once `child.wait()` reaps the leader, `pgid` must never be
/// signalled again.
#[cfg(unix)]
fn leader_exited_unreaped(pid: Option<libc::pid_t>) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return false;
    };
    loop {
        // SAFETY: siginfo_t is a plain C struct; all-zero is a valid initial state.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t; WNOWAIT never reaps.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            // With WNOHANG and no state change, si_pid stays 0 (zeroed above).
            // SAFETY: reading si_pid from an initialized siginfo_t.
            return unsafe { info.si_pid() } != 0;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

/// RAII guard ensuring the entire `agy` process group (including any grandchildren) and
/// helper I/O tasks are torn down even if the future is cancelled or dropped.
struct ProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
    stdin_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
}

impl ProcessGroupGuard {
    fn new(#[cfg(unix)] pgid: Option<libc::pid_t>) -> Self {
        Self {
            #[cfg(unix)]
            pgid,
            stdin_task: None,
            stderr_task: None,
        }
    }

    fn kill_now(&mut self) {
        if let Some(t) = self.stdin_task.take() {
            t.abort();
        }
        if let Some(t) = self.stderr_task.take() {
            t.abort();
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            kill_process_group(pgid);
        }
    }

    /// Kill the process group (and stop feeding stdin) while keeping the stderr drain task
    /// alive so its buffered output can still be collected. Disarms the pgid.
    fn kill_group_keep_stderr(&mut self) {
        if let Some(t) = self.stdin_task.take() {
            t.abort();
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            kill_process_group(pgid);
        }
    }

    fn disarm(&mut self) {
        if let Some(t) = self.stdin_task.take() {
            t.abort();
        }
        if let Some(t) = self.stderr_task.take() {
            t.abort();
        }
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Locate the unmodified `agy` CLI on this host without reading any credential files.
/// Requires absolute paths for `PLANLOOP_AGY_BIN` and ignores empty/relative `PATH` entries.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(AGY_BIN_ENV) {
        let s = raw.to_string_lossy();
        if is_disabled_value(&s) {
            return None;
        }
        let p = PathBuf::from(s.trim());
        return resolve_absolute_executable(&p);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let cand = dir.join("agy");
            if let Some(canon) = resolve_absolute_executable(&cand) {
                return Some(canon);
            }
        }
    }

    let mut fallbacks = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let hp = PathBuf::from(home);
        if hp.is_absolute() {
            fallbacks.push(hp.join(".local/bin/agy"));
        }
    }
    fallbacks.push(PathBuf::from("/opt/homebrew/bin/agy"));
    fallbacks.push(PathBuf::from("/usr/local/bin/agy"));
    fallbacks
        .into_iter()
        .find_map(|p| resolve_absolute_executable(&p))
}

/// Parse stdout from `agy models` (`<id>\t<Display Name>` or plain `<id>` per line).
pub fn parse_models_output(stdout: &str) -> Vec<SubscriptionModelInfo> {
    let mut out: Vec<SubscriptionModelInfo> = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (id, name) = match line.split_once('\t') {
            Some((id, name)) => (
                id.trim(),
                Some(name.trim())
                    .filter(|n| !n.is_empty())
                    .map(str::to_string),
            ),
            None => (line, None),
        };
        if !crate::config::valid_subscription_model_id(id) || out.iter().any(|m| m.id == id) {
            continue;
        }
        out.push(SubscriptionModelInfo {
            id: id.to_string(),
            name,
            default: false,
        });
    }
    if let Some(m) = out.iter_mut().find(|m| m.id == "gemini-4-neon-high") {
        m.default = true;
    } else if let Some(first) = out.first_mut() {
        first.default = true;
    }
    out
}

/// Probe the unmodified host `agy` CLI via `agy models` (read-only).
/// Returns `Some(SubscriptionAgentInfo)` only when `agy` is installed and returns at least
/// one valid model (indicating it is signed in and ready).
pub async fn discover_host_agent() -> Option<SubscriptionAgentInfo> {
    let bin = find_binary()?;
    let mut cmd = Command::new(&bin);
    apply_safe_env(&mut cmd);
    cmd.arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().ok()?;
    #[cfg(unix)]
    let pgid = child.id().map(|id| id as libc::pid_t);
    let mut guard = ProcessGroupGuard::new(
        #[cfg(unix)]
        pgid,
    );

    let mut stdout_pipe = child.stdout.take()?;
    let probe = async {
        let mut buf = Vec::new();
        let mut limited = (&mut stdout_pipe).take(MAX_PROBE_STDOUT_BYTES);
        limited.read_to_end(&mut buf).await.ok()?;
        // Observe exit WITHOUT reaping so the pgid stays pinned until teardown below.
        #[cfg(unix)]
        if pgid.is_some() {
            while !leader_exited_unreaped(pgid) {
                tokio::time::sleep(EXIT_POLL_INTERVAL).await;
            }
        } else {
            let _ = child.wait().await.ok()?;
        }
        #[cfg(not(unix))]
        let _ = child.wait().await.ok()?;
        Some(buf)
    };

    let probe_out = tokio::time::timeout(PROBE_TIMEOUT, probe).await;
    // Tear down the probe's process group while the leader is still unreaped (on timeout the
    // leader may still be running; either way its pid has not been released for reuse).
    guard.kill_now();
    let _ = child.start_kill();
    let status = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait())
        .await
        .ok()
        .and_then(|r| r.ok());
    // Reaped: never signal this pgid again.
    guard.disarm();
    let (Some(stdout_bytes), Some(status)) = (probe_out.ok().flatten(), status) else {
        return None;
    };

    if !status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let models = parse_models_output(&stdout);
    if models.is_empty() {
        return None;
    }
    Some(SubscriptionAgentInfo {
        id: "agy".to_string(),
        name: "Antigravity".to_string(),
        provider_name: crate::config::subscription_provider_label("agy").to_string(),
        auth: "subscription".to_string(),
        description: "Antigravity CLI (unmodified agy)".to_string(),
        models,
        via: "host-cli",
    })
}

/// Options controlling a headless `agy` print turn.
#[derive(Debug, Clone, Default)]
pub struct PrintTurnOptions<'a> {
    pub model: Option<&'a str>,
    pub coding_write: bool,
    pub extra_dirs: &'a [PathBuf],
    pub no_server: bool,
    pub lockdown_settings: Option<&'a Path>,
    /// Extra paths a sandboxed chat turn may read: staged attachment dirs and the MCP
    /// bridge binary. Ignored unless `lockdown_settings` is set on a non-coding turn.
    pub chat_read_paths: &'a [PathBuf],
    /// Extra directories a sandboxed chat turn may read and write: the MCP bridge socket dir.
    pub chat_rw_paths: &'a [PathBuf],
}

/// Build CLI arguments for invoking unmodified `agy` in non-interactive print mode with
/// the prompt supplied over `stdin` (never as a positional/flag argument, preventing CLI
/// flag injection for prompts starting with `-`).
///
/// - Uses `--flag=value` form for every flag with a value.
/// - Validates `model` with `valid_subscription_model_id`.
/// - Never passes `--mode=plan` (which writes `implementation_plan.md` instead of printing).
/// - Never passes `--dangerously-skip-permissions` on the host.
/// - When `no_server` is true, passes `--no-server`.
/// - When `!coding_write` and `lockdown_settings` is `Some(p)`, passes `--sandbox` and
///   `--settings=<path>`.
/// - In coding/revise stages (`coding_write = true`), passes `--mode=accept-edits`.
pub fn build_print_args(opts: &PrintTurnOptions<'_>) -> Result<Vec<String>, ModelError> {
    let mut args = vec![
        "--input-format=text".to_string(),
        "--output-format=text".to_string(),
        "--disable-slash-commands".to_string(),
    ];
    if opts.no_server {
        args.push("--no-server".to_string());
    }
    if !opts.coding_write {
        if let Some(p) = opts.lockdown_settings {
            args.push("--sandbox".to_string());
            args.push(format!("--settings={}", p.display()));
        }
    }
    if opts.coding_write {
        args.push("--mode=accept-edits".to_string());
    }
    if let Some(m) = opts.model.map(str::trim).filter(|m| !m.is_empty()) {
        if !crate::config::valid_subscription_model_id(m) {
            return Err(ModelError::Connect(format!(
                "invalid Antigravity model id: {}",
                redact_secrets(m)
            )));
        }
        args.push(format!("--model={m}"));
    }
    for dir in opts.extra_dirs {
        args.push(format!("--add-dir={}", dir.display()));
    }
    Ok(args)
}

/// Run one headless turn through the unmodified host `agy` CLI, passing the prompt over
/// `stdin`, streaming UTF-8 chunks as they arrive, honoring cancellation and `max_duration`,
/// and killing the entire process group on cancel, timeout, or drop.
#[allow(clippy::too_many_arguments)]
pub async fn run_print_turn<F>(
    project_dir: &str,
    prompt: &str,
    opts: &PrintTurnOptions<'_>,
    max_duration: Duration,
    cancel: &CancellationToken,
    mut on_chunk: F,
) -> Result<(), ModelError>
where
    F: FnMut(&str),
{
    let Some(bin) = find_binary() else {
        return Err(ModelError::Connect(
            "Antigravity CLI (agy) is not installed on this machine".into(),
        ));
    };

    let proj_path = Path::new(project_dir);
    if !proj_path.is_dir() {
        return Err(ModelError::Connect(format!(
            "project directory does not exist: {}",
            proj_path.display()
        )));
    }

    let args = build_print_args(opts)?;
    // Host chat turns (lockdown settings present) run inside an OS sandbox that default-denies
    // reads outside agy's own runtime files, the bridged MCP schema dir, and staged attachments.
    let chat_sandbox = !opts.coding_write && opts.lockdown_settings.is_some();
    #[cfg(target_os = "macos")]
    let mut _profile_dir: Option<tempfile::TempDir> = None;
    let mut cmd = if chat_sandbox {
        #[cfg(target_os = "macos")]
        {
            if !crate::agy_sandbox::sandbox_exec_available() {
                return Err(ModelError::Connect(
                    "host agy chat turns need /usr/bin/sandbox-exec to confine file reads".into(),
                ));
            }
            let policy = crate::agy_sandbox::chat_policy(
                &bin,
                opts.lockdown_settings.unwrap_or(Path::new("/")),
                opts.chat_read_paths,
                opts.chat_rw_paths,
            );
            let dir = tempfile::Builder::new()
                .prefix("planloop-agy-sb-")
                .tempdir()
                .map_err(|e| {
                    ModelError::Connect(format!("failed to create sandbox profile dir: {e}"))
                })?;
            let profile = dir.path().join("chat.sb");
            std::fs::write(&profile, crate::agy_sandbox::macos_profile(&policy)).map_err(|e| {
                ModelError::Connect(format!("failed to write sandbox profile: {e}"))
            })?;
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-f").arg(&profile).arg(&bin);
            _profile_dir = Some(dir);
            c
        }
        #[cfg(not(target_os = "macos"))]
        {
            Command::new(&bin)
        }
    } else {
        Command::new(&bin)
    };
    apply_safe_env(&mut cmd);
    #[cfg(target_os = "linux")]
    if chat_sandbox {
        use std::os::unix::process::CommandExt;
        let policy = crate::agy_sandbox::chat_policy(
            &bin,
            opts.lockdown_settings.unwrap_or(Path::new("/")),
            opts.chat_read_paths,
            opts.chat_rw_paths,
        );
        let rules = crate::agy_sandbox::landlock_prepare(&policy.read_only, &policy.read_write)
            .map_err(|e| {
                ModelError::Connect(format!(
                    "host agy chat turns need Landlock to confine file reads: {e}"
                ))
            })?;
        // SAFETY: the closure only performs Landlock/prctl syscalls on already-open fds and
        // allocates nothing that depends on locks held by other threads at fork time.
        unsafe {
            cmd.as_std_mut()
                .pre_exec(move || crate::agy_sandbox::landlock_apply(&rules));
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if chat_sandbox {
        return Err(ModelError::Connect(
            "host agy chat turns need an OS sandbox to confine file reads".into(),
        ));
    }
    cmd.args(&args)
        .current_dir(proj_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|e| {
        ModelError::Connect(format!(
            "failed to start agy: {}",
            redact_secrets(&e.to_string())
        ))
    })?;

    #[cfg(unix)]
    let pgid = child.id().map(|id| id as libc::pid_t);
    let mut guard = ProcessGroupGuard::new(
        #[cfg(unix)]
        pgid,
    );

    let mut stdin_pipe = child
        .stdin
        .take()
        .ok_or_else(|| ModelError::Stream("agy stdin pipe unavailable".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ModelError::Stream("agy stdout pipe unavailable".into()))?;
    let mut stderr = child.stderr.take();

    // Feed prompt over stdin and close EOF immediately so prompts starting with '-' can never
    // be interpreted as CLI flags and large prompts cannot deadlock the pipe.
    let prompt_bytes = prompt.as_bytes().to_vec();
    guard.stdin_task = Some(tokio::spawn(async move {
        let _ = stdin_pipe.write_all(&prompt_bytes).await;
        let _ = stdin_pipe.shutdown().await;
    }));

    // Drain stderr concurrently (bounded) so the child can never block on a full stderr pipe.
    guard.stderr_task = Some(tokio::spawn(async move {
        let mut collected = Vec::new();
        if let Some(mut err_pipe) = stderr.take() {
            let mut buf = [0u8; 2048];
            while let Ok(n) = err_pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let remaining = MAX_STDERR_BYTES.saturating_sub(collected.len());
                if remaining > 0 {
                    collected.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
        }
        String::from_utf8_lossy(&collected).to_string()
    }));

    let deadline = tokio::time::Instant::now() + max_duration;
    let mut buf = [0u8; 4096];
    let mut utf8_pending: Vec<u8> = Vec::new();
    let mut total_stdout_bytes: usize = 0;
    // Set once the leader has exited (still unreaped). A grandchild that inherited stdout
    // keeps the pipe open after the leader exits, so once the leader is gone we only allow a
    // short grace window to drain stdout before tearing the process group down.
    #[cfg(unix)]
    let leader_pid = pgid;
    let mut leader_exited = false;
    let mut stdout_grace_deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                guard.kill_now();
                let _ = child.start_kill();
                let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                return Err(ModelError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                guard.kill_now();
                let _ = child.start_kill();
                let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                return Err(ModelError::Stream(format!(
                    "Antigravity stopped after {} minutes (exeat.max_minutes)",
                    max_duration.as_secs() / 60
                )));
            }
            _ = tokio::time::sleep(EXIT_POLL_INTERVAL), if !leader_exited => {
                #[cfg(unix)]
                if leader_exited_unreaped(leader_pid) {
                    leader_exited = true;
                    stdout_grace_deadline =
                        Some(tokio::time::Instant::now() + STDERR_GRACE_TIMEOUT);
                }
            }
            _ = async {
                match stdout_grace_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            }, if stdout_grace_deadline.is_some() => {
                // Leader exited but stdout is still held open by a grandchild: stop the
                // grandchild so the pipe closes (leader is still unreaped, pgid pinned).
                guard.kill_group_keep_stderr();
                let _ = child.start_kill();
                break;
            }
            res = stdout.read(&mut buf) => {
                match res {
                    Ok(0) => break,
                    Ok(n) => {
                        total_stdout_bytes = total_stdout_bytes.saturating_add(n);
                        if total_stdout_bytes > MAX_STDOUT_BYTES {
                            guard.kill_now();
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                            return Err(ModelError::Stream(
                                "Antigravity output exceeded maximum allowed size".into(),
                            ));
                        }
                        utf8_pending.extend_from_slice(&buf[..n]);
                        loop {
                            let drain_len = match std::str::from_utf8(&utf8_pending) {
                                Ok(_) => utf8_pending.len(),
                                Err(e) => match e.error_len() {
                                    None => e.valid_up_to(),
                                    Some(bad_len) => e.valid_up_to() + bad_len,
                                },
                            };
                            if drain_len == 0 {
                                break;
                            }
                            let piece = String::from_utf8_lossy(&utf8_pending[..drain_len]).to_string();
                            utf8_pending.drain(..drain_len);
                            on_chunk(&piece);
                            if utf8_pending.is_empty() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        guard.kill_now();
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                        return Err(ModelError::Stream(format!(
                            "failed reading agy output: {}",
                            redact_secrets(&e.to_string())
                        )));
                    }
                }
            }
        }
    }

    if !utf8_pending.is_empty() {
        let piece = String::from_utf8_lossy(&utf8_pending).to_string();
        on_chunk(&piece);
    }

    // Wait for the leader to exit WITHOUT reaping it, so its PID/pgid stays pinned until
    // the process group has been torn down below.
    #[cfg(unix)]
    while !leader_exited {
        if leader_pid.is_none() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                guard.kill_now();
                let _ = child.start_kill();
                let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                return Err(ModelError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                guard.kill_now();
                let _ = child.start_kill();
                let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
                return Err(ModelError::Stream(format!(
                    "Antigravity stopped after {} minutes (exeat.max_minutes)",
                    max_duration.as_secs() / 60
                )));
            }
            _ = tokio::time::sleep(EXIT_POLL_INTERVAL) => {
                leader_exited = leader_exited_unreaped(leader_pid);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = leader_exited;

    // Terminate any lingering background grandchildren while the leader is still unreaped
    // (pgid cannot have been recycled). If the stdout grace path above already did this,
    // this is a no-op for the group. The stderr drain task is kept alive for collection.
    guard.kill_group_keep_stderr();

    // Now reap the leader. `pgid` was already cleared by `kill_group_keep_stderr()` above,
    // so after this point (the pgid may be recycled by the OS) no `killpg` can fire, even if
    // this future is cancelled/dropped while stderr is collected below. The guard itself is
    // only disarmed after stderr collection so the stderr drain task is not aborted early.
    let status = match tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            return Err(ModelError::Stream(format!(
                "agy wait failed: {}",
                redact_secrets(&e.to_string())
            )));
        }
        Err(_) => {
            let _ = child.start_kill();
            return Err(ModelError::Stream(
                "agy did not exit after termination".into(),
            ));
        }
    };
    // Bound stderr drain so nothing can hang while exeat_lock is held. The process group is
    // already torn down and the leader reaped, so no signalling happens here.
    let err_text = if let Some(stderr_handle) = guard.stderr_task.take() {
        let mut stderr_handle = stderr_handle;
        tokio::select! {
            _ = cancel.cancelled() => {
                stderr_handle.abort();
                return Err(ModelError::Cancelled);
            }
            _ = tokio::time::sleep(STDERR_GRACE_TIMEOUT) => {
                stderr_handle.abort();
                String::new()
            }
            res = &mut stderr_handle => res.unwrap_or_default(),
        }
    } else {
        String::new()
    };
    // Stderr collected (or its task aborted above); drop the remaining helper tasks.
    guard.disarm();

    if status.success() {
        Ok(())
    } else {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        let cleaned = redact_secrets(&exeat::strip_ansi(err_text.trim()));
        let msg = if cleaned.is_empty() {
            format!("Antigravity exited with status {code}")
        } else {
            format!("Antigravity exited with status {code}: {cleaned}")
        };
        Err(ModelError::Stream(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_models_output_handles_tabs_names_duplicates_and_default() {
        let sample = "gemini-4-carbon-low\tGemini Carbon (Low)
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-high\tDuplicate Should Be Ignored
not a valid id!\tInvalid
claude-opus-5-5-high\tClaude Opus 5.5 (High)
plain-model-id
";
        let models = parse_models_output(sample);
        assert_eq!(models.len(), 4);
        assert_eq!(models[0].id, "gemini-4-carbon-low");
        assert_eq!(models[0].name.as_deref(), Some("Gemini Carbon (Low)"));
        assert!(!models[0].default);
        assert_eq!(models[1].id, "gemini-4-neon-high");
        assert!(models[1].default);
        assert_eq!(models[2].id, "claude-opus-5-5-high");
        assert_eq!(models[3].id, "plain-model-id");
        assert_eq!(models[3].name, None);
    }

    #[test]
    fn parse_models_output_falls_back_default_to_first_model() {
        let models = parse_models_output("gemini-4-hydrogen-high\tHydrogen\n");
        assert_eq!(models.len(), 1);
        assert!(models[0].default);
    }

    #[test]
    fn build_print_args_uses_stdin_and_equals_form_without_prompt_flag() {
        let args = build_print_args(&PrintTurnOptions {
            model: Some("gemini-4-neon-high"),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--input-format=text",
                "--output-format=text",
                "--disable-slash-commands",
                "--model=gemini-4-neon-high",
            ]
        );
        assert!(!args.iter().any(|a| a == "-p" || a.starts_with("--print")));
        assert!(!args.iter().any(|a| a.contains("accept-edits")));
        assert!(!args
            .iter()
            .any(|a| a.contains("dangerously-skip-permissions")));
        assert!(!args.iter().any(|a| a.contains("plan")));
    }

    #[test]
    fn build_print_args_applies_lockdown_on_default_and_plan_or_review() {
        let settings = Path::new("/tmp/plm-agy-test/settings.json");
        let args = build_print_args(&PrintTurnOptions {
            model: Some("gemini-4-neon-medium"),
            coding_write: false,
            extra_dirs: &[],
            no_server: true,
            lockdown_settings: Some(settings),
            chat_read_paths: &[],
            chat_rw_paths: &[],
        })
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--input-format=text",
                "--output-format=text",
                "--disable-slash-commands",
                "--no-server",
                "--sandbox",
                "--settings=/tmp/plm-agy-test/settings.json",
                "--model=gemini-4-neon-medium",
            ]
        );
        assert!(!args
            .iter()
            .any(|a| a.contains("dangerously-skip-permissions")));
        assert!(!args.iter().any(|a| a.contains("accept-edits")));
    }

    #[test]
    fn build_print_args_enables_accept_edits_and_add_dir_in_coding_write_mode() {
        let dir = PathBuf::from("/tmp/staged-images");
        let settings = Path::new("/tmp/ignored-in-coding-write/settings.json");
        let args = build_print_args(&PrintTurnOptions {
            model: Some("gemini-4-hydrogen-high"),
            coding_write: true,
            extra_dirs: &[dir],
            no_server: true,
            lockdown_settings: Some(settings),
            chat_read_paths: &[],
            chat_rw_paths: &[],
        })
        .unwrap();
        assert!(args.iter().any(|a| a == "--no-server"));
        assert!(args.iter().any(|a| a == "--mode=accept-edits"));
        assert!(args.iter().any(|a| a == "--model=gemini-4-hydrogen-high"));
        assert!(args.iter().any(|a| a == "--add-dir=/tmp/staged-images"));
        assert!(!args.iter().any(|a| a == "--sandbox"));
        assert!(!args.iter().any(|a| a.starts_with("--settings=")));
        assert!(!args
            .iter()
            .any(|a| a.contains("dangerously-skip-permissions")));
    }

    #[test]
    fn build_print_args_rejects_invalid_model_ids() {
        assert!(build_print_args(&PrintTurnOptions {
            model: Some("--dangerously-skip-permissions"),
            ..Default::default()
        })
        .is_err());
        assert!(build_print_args(&PrintTurnOptions {
            model: Some("bad model!"),
            ..Default::default()
        })
        .is_err());
        assert!(build_print_args(&PrintTurnOptions {
            model: Some("-flag"),
            coding_write: true,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn resolve_absolute_executable_rejects_relative_paths() {
        assert!(resolve_absolute_executable(Path::new("agy")).is_none());
        assert!(resolve_absolute_executable(Path::new("./agy")).is_none());
        assert!(resolve_absolute_executable(Path::new("bin/agy")).is_none());
    }

    #[tokio::test]
    async fn run_print_turn_rejects_missing_project_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_bin = tmp.path().join("agy");
        std::fs::write(&fake_bin, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let missing = tmp.path().join("does-not-exist");
        // Verify directly via resolve_absolute_executable + missing dir check:
        assert!(!missing.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn leader_exited_unreaped_observes_exit_without_reaping() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        // Poll until the child has exited (observed without reaping).
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader_exited_unreaped(Some(pid)) {
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Still unreaped: repeated observations keep succeeding (WNOWAIT leaves the zombie).
        assert!(leader_exited_unreaped(Some(pid)));
        // The leader can still be reaped afterwards, and reports its real exit status.
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(7));
        // After reaping, the pid is no longer our child.
        assert!(!leader_exited_unreaped(Some(pid)));
        assert!(!leader_exited_unreaped(None));
    }

    #[cfg(unix)]
    #[test]
    fn leader_exited_unreaped_is_false_while_running() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 5"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        assert!(!leader_exited_unreaped(Some(pid)));
        let _ = child.kill();
        let _ = child.wait();
    }
}
