//! Unmodified Antigravity CLI (`agy -p`) discovery and headless execution.
//!
//! Google's Antigravity terms of service allow third-party harnesses to invoke the
//! unmodified `agy` CLI in headless mode (`agy -p`) or ACP (`agy acp`) as a coding
//! subagent, using `agy`'s own native login flow. This module NEVER reads OS keychains,
//! credential files, or OAuth tokens, and NEVER exposes `agy` as a raw model proxy.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::exeat::{self, SubscriptionAgentInfo, SubscriptionModelInfo};
use crate::model::ModelError;
use planloop_contract::redact_secrets;

/// Environment variable to override the host `agy` binary path (or set to `""` / `"none"`
/// to disable host `agy` discovery).
pub const AGY_BIN_ENV: &str = "PLANLOOP_AGY_BIN";

/// Maximum time to wait for a read-only `agy models` discovery probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// How long a host `agy` discovery result is cached when `PLANLOOP_AGY_BIN` is unset.
pub const CACHE_TTL: Duration = Duration::from_secs(60);

/// Maximum stderr bytes retained from a headless `agy -p` run for error reporting.
const MAX_STDERR_BYTES: usize = 16 * 1024;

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

/// Whether `PLANLOOP_AGY_BIN` explicitly overrides host `agy` with a non-empty binary path.
pub fn explicit_bin_override() -> bool {
    std::env::var(AGY_BIN_ENV)
        .ok()
        .is_some_and(|v| !is_disabled_value(&v))
}

fn is_disabled_value(v: &str) -> bool {
    let t = v.trim();
    t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") || t == "0"
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

/// Locate the unmodified `agy` CLI on this host without reading any credential files.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(AGY_BIN_ENV) {
        let s = raw.to_string_lossy();
        if is_disabled_value(&s) {
            return None;
        }
        let p = PathBuf::from(s.trim());
        return is_executable(&p).then_some(p);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("agy");
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }

    let mut fallbacks = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        fallbacks.push(PathBuf::from(home).join(".local/bin/agy"));
    }
    fallbacks.push(PathBuf::from("/opt/homebrew/bin/agy"));
    fallbacks.push(PathBuf::from("/usr/local/bin/agy"));
    fallbacks.into_iter().find(|p| is_executable(p))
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
    cmd.arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_models_output(&stdout);
    if models.is_empty() {
        return None;
    }
    Some(SubscriptionAgentInfo {
        id: "agy".to_string(),
        name: "Antigravity".to_string(),
        provider_name: crate::config::subscription_provider_label("agy").to_string(),
        auth: "subscription".to_string(),
        description: "Antigravity CLI (unmodified agy -p)".to_string(),
        models,
        via: "host-cli",
    })
}

/// Build CLI arguments for invoking unmodified `agy` in headless print mode (`agy -p`).
///
/// - Never passes `--mode plan`: `agy --mode plan` writes an internal `implementation_plan.md`
///   artifact and asks for approval instead of printing plan markdown to stdout.
/// - Never passes `--dangerously-skip-permissions` on the host.
/// - In coding/revise stages (`coding_write = true`), passes `--mode accept-edits` so file
///   edits succeed non-interactively.
pub fn build_print_args(
    prompt: &str,
    model: Option<&str>,
    coding_write: bool,
    extra_dirs: &[PathBuf],
) -> Vec<String> {
    let mut args = vec![
        "--output-format".to_string(),
        "text".to_string(),
        "--disable-slash-commands".to_string(),
    ];
    if coding_write {
        args.push("--mode".to_string());
        args.push("accept-edits".to_string());
    }
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    for dir in extra_dirs {
        args.push("--add-dir".to_string());
        args.push(dir.display().to_string());
    }
    args.push("-p".to_string());
    args.push(prompt.to_string());
    args
}

/// Extra CLI arguments appended to `exeat` `POST /v1/runs` (`body.command`) for `agy`.
pub fn exeat_command_args(coding_write: bool) -> Vec<String> {
    if coding_write {
        vec!["--mode".to_string(), "accept-edits".to_string()]
    } else {
        Vec::new()
    }
}

/// Run one headless turn through the unmodified host `agy -p` CLI, streaming UTF-8 chunks
/// as they arrive, honoring cancellation and `max_duration`.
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

    let args = build_print_args(prompt, model, coding_write, extra_dirs);
    let mut cmd = Command::new(&bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let proj_path = Path::new(project_dir);
    if proj_path.is_dir() {
        cmd.current_dir(proj_path);
    }

    let mut child = cmd.spawn().map_err(|e| {
        ModelError::Connect(format!(
            "failed to start agy: {}",
            redact_secrets(&e.to_string())
        ))
    })?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ModelError::Stream("agy stdout pipe unavailable".into()))?;
    let mut stderr = child.stderr.take();

    // Drain stderr concurrently (bounded) so the child can never block on a full stderr pipe.
    let stderr_task = tokio::spawn(async move {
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
    });

    let deadline = tokio::time::Instant::now() + max_duration;
    let mut buf = [0u8; 4096];
    let mut utf8_pending: Vec<u8> = Vec::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                return Err(ModelError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                return Err(ModelError::Stream(format!(
                    "Antigravity stopped after {} minutes (exeat.max_minutes)",
                    max_duration.as_secs() / 60
                )));
            }
            res = stdout.read(&mut buf) => {
                match res {
                    Ok(0) => break,
                    Ok(n) => {
                        utf8_pending.extend_from_slice(&buf[..n]);
                        let valid_len = match std::str::from_utf8(&utf8_pending) {
                            Ok(_) => utf8_pending.len(),
                            Err(e) if e.error_len().is_none() => e.valid_up_to(),
                            Err(_) => utf8_pending.len(),
                        };
                        if valid_len > 0 {
                            let piece = String::from_utf8_lossy(&utf8_pending[..valid_len]).to_string();
                            utf8_pending.drain(..valid_len);
                            on_chunk(&piece);
                        }
                    }
                    Err(e) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        stderr_task.abort();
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
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return Err(ModelError::Cancelled);
        }
        _ = tokio::time::sleep_until(deadline) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return Err(ModelError::Stream(format!(
                "Antigravity stopped after {} minutes (exeat.max_minutes)",
                max_duration.as_secs() / 60
            )));
        }
        st = child.wait() => {
            st.map_err(|e| ModelError::Stream(format!("agy wait failed: {}", redact_secrets(&e.to_string()))))?
        }
    };

    let err_text = stderr_task.await.unwrap_or_default();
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
        let got = parse_models_output(sample);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].id, "gemini-4-carbon-low");
        assert_eq!(got[0].name.as_deref(), Some("Gemini Carbon (Low)"));
        assert!(!got[0].default);

        assert_eq!(got[1].id, "gemini-4-neon-high");
        assert_eq!(got[1].name.as_deref(), Some("Gemini Neon (High)"));
        assert!(got[1].default, "gemini-4-neon-high is preferred default");

        assert_eq!(got[2].id, "claude-opus-5-5-high");
        assert_eq!(got[3].id, "plain-model-id");
        assert_eq!(got[3].name, None);
    }

    #[test]
    fn parse_models_output_marks_first_as_default_when_neon_high_absent() {
        let got = parse_models_output("gemini-4-hydrogen-high\tGemini Hydrogen (High)\n");
        assert_eq!(got.len(), 1);
        assert!(got[0].default);
    }

    #[test]
    fn build_print_args_respects_stage_mode_and_never_uses_plan_or_bypass() {
        let default_args = build_print_args("Make a plan", Some("gemini-4-neon-high"), false, &[]);
        assert_eq!(
            default_args,
            vec![
                "--output-format",
                "text",
                "--disable-slash-commands",
                "--model",
                "gemini-4-neon-high",
                "-p",
                "Make a plan",
            ]
        );
        assert!(
            !default_args
                .iter()
                .any(|a| a == "--mode" || a == "plan" || a.contains("dangerously")),
            "default/plan mode must not pass --mode plan or bypass flags: {default_args:?}"
        );

        let write_args =
            build_print_args("Edit main.rs", Some("gemini-4-hydrogen-high"), true, &[]);
        assert_eq!(
            write_args,
            vec![
                "--output-format",
                "text",
                "--disable-slash-commands",
                "--mode",
                "accept-edits",
                "--model",
                "gemini-4-hydrogen-high",
                "-p",
                "Edit main.rs",
            ]
        );
        assert!(
            !write_args.iter().any(|a| a.contains("dangerously")),
            "host coding mode must not pass --dangerously-skip-permissions: {write_args:?}"
        );

        let bare_args = build_print_args("Hello", None, false, &[]);
        let with_dir = build_print_args(
            "Read receipt",
            Some(DEFAULT_CHAT_MODEL),
            false,
            &[PathBuf::from("/tmp/conv/attachments")],
        );
        assert!(with_dir
            .windows(2)
            .any(|w| w == ["--add-dir", "/tmp/conv/attachments"]));
        assert_eq!(
            bare_args,
            vec![
                "--output-format",
                "text",
                "--disable-slash-commands",
                "-p",
                "Hello",
            ]
        );
    }

    #[test]
    fn exeat_command_args_only_enables_accept_edits_in_coding_write_mode() {
        assert!(exeat_command_args(false).is_empty());
        assert_eq!(exeat_command_args(true), vec!["--mode", "accept-edits"]);
    }
}
