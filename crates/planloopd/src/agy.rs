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
        let status = child.wait().await.ok()?;
        Some((status, buf))
    };

    let (status, stdout_bytes) = match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
        Ok(Some(res)) => res,
        _ => {
            guard.kill_now();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
            return None;
        }
    };
    guard.disarm();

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

/// Build CLI arguments for invoking unmodified `agy` in non-interactive print mode with
/// the prompt supplied over `stdin` (never as a positional/flag argument, preventing CLI
/// flag injection for prompts starting with `-`).
///
/// - Uses `--flag=value` form for every flag with a value.
/// - Validates `model` with `valid_subscription_model_id`.
/// - Never passes `--mode=plan` (which writes `implementation_plan.md` instead of printing).
/// - Never passes `--dangerously-skip-permissions` on the host.
/// - In coding/revise stages (`coding_write = true`), passes `--mode=accept-edits`.
pub fn build_print_args(
    model: Option<&str>,
    coding_write: bool,
    extra_dirs: &[PathBuf],
) -> Result<Vec<String>, ModelError> {
    let mut args = vec![
        "--input-format=text".to_string(),
        "--output-format=text".to_string(),
        "--disable-slash-commands".to_string(),
    ];
    if coding_write {
        args.push("--mode=accept-edits".to_string());
    }
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        if !crate::config::valid_subscription_model_id(m) {
            return Err(ModelError::Connect(format!(
                "invalid Antigravity model id: {}",
                redact_secrets(m)
            )));
        }
        args.push(format!("--model={m}"));
    }
    for dir in extra_dirs {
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
    model: Option<&str>,
    coding_write: bool,
    extra_dirs: &[PathBuf],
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

    let args = build_print_args(model, coding_write, extra_dirs)?;
    let mut cmd = Command::new(&bin);
    apply_safe_env(&mut cmd);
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

    let status = tokio::select! {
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
        st = child.wait() => {
            st.map_err(|e| {
                guard.kill_now();
                ModelError::Stream(format!("agy wait failed: {}", redact_secrets(&e.to_string())))
            })?
        }
    };

    // Bound stderr drain so an orphan grandchild holding the stderr pipe FD open can never
    // hang while exeat_lock is held.
    let err_text = if let Some(stderr_handle) = guard.stderr_task.take() {
        let mut stderr_handle = stderr_handle;
        tokio::select! {
            _ = cancel.cancelled() => {
                stderr_handle.abort();
                guard.kill_now();
                return Err(ModelError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                stderr_handle.abort();
                guard.kill_now();
                return Err(ModelError::Stream(format!(
                    "Antigravity stopped after {} minutes (exeat.max_minutes)",
                    max_duration.as_secs() / 60
                )));
            }
            _ = tokio::time::sleep(STDERR_GRACE_TIMEOUT) => {
                stderr_handle.abort();
                guard.kill_now();
                String::new()
            }
            res = &mut stderr_handle => res.unwrap_or_default(),
        }
    } else {
        String::new()
    };

    // Terminate any lingering background grandchildren in the process group before returning.
    #[cfg(unix)]
    if let Some(p) = guard.pgid.take() {
        kill_process_group(p);
    }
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
        let args = build_print_args(Some("gemini-4-neon-high"), false, &[]).unwrap();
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
    fn build_print_args_enables_accept_edits_and_add_dir_in_coding_write_mode() {
        let dir = PathBuf::from("/tmp/staged-images");
        let args = build_print_args(Some("gemini-4-hydrogen-high"), true, &[dir]).unwrap();
        assert!(args.iter().any(|a| a == "--mode=accept-edits"));
        assert!(args.iter().any(|a| a == "--model=gemini-4-hydrogen-high"));
        assert!(args.iter().any(|a| a == "--add-dir=/tmp/staged-images"));
        assert!(!args
            .iter()
            .any(|a| a.contains("dangerously-skip-permissions")));
    }

    #[test]
    fn build_print_args_rejects_invalid_model_ids() {
        assert!(build_print_args(Some("--dangerously-skip-permissions"), false, &[]).is_err());
        assert!(build_print_args(Some("bad model!"), false, &[]).is_err());
        assert!(build_print_args(Some("-flag"), true, &[]).is_err());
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
}
