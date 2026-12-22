//! Unix-socket MCP bridge for subscription coding CLIs (`agy`, `claude`, `codex`, `grok`)
//! plus per-CLI MCP config builders, RAII guards, and strict lockdown settings.
//!
//! planloopd exposes its `Toolbox` (host MCP servers like Musterbook, `schedule.*`,
//! `transcript.*`, `user.*`, `preview.*`, `kip.*`, `exeat.run`) over a 0600 Unix domain socket inside a 0700
//! tempdir. The CLI spawns `planloopd mcp-bridge --socket <sock>`, which relays newline-
//! delimited JSON-RPC 2.0 between stdio and the Unix socket. All tool calls flow through
//! `Engine::exec_bridged_tool` so allow/ask/deny policies, `ask_person` approvals, secret
//! redaction, trace events, and SSE notifications apply identically to native model turns.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use planloop_contract::redact_secrets;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::engine::{Engine, PlanView, SubscriptionAgentMode};
use crate::model;
use crate::tools::Toolbox;
use crate::util::new_id;

/// Optional override for the `planloopd` binary path used in MCP client configs.
pub const BRIDGE_BIN_ENV: &str = "PLANLOOP_MCP_BRIDGE_BIN";

/// Maximum Unix domain socket path length (macOS `sun_path` limit is 104 bytes including NUL).
const MAX_UNIX_SOCKET_LEN: usize = 103;
/// Bridged tools that can change files in the workspace. Only a successful call to one of
/// these counts as a write for automatic preview cards; notifications, questions to the
/// person, reminders and failed or denied writes don't.
const FILE_WRITE_TOOLS: &[&str] = &["exeat.write", "exeat.edit", "exeat.exec"];

/// Short Unix socket filename inside the bridge tempdir to stay under `MAX_UNIX_SOCKET_LEN`.
const SOCKET_FILENAME: &str = "b.sock";

/// Length of `"/plm-XXXXXX/b.sock"` appended to the tempdir base directory.
const TEMPDIR_SUFFIX_LEN: usize = "/plm-XXXXXX/b.sock".len();

/// Bounded wait for active request handlers in a connection (`> EXEAT_STOP_GRACE` = 15s).
const CONN_DRAIN_TIMEOUT: Duration = Duration::from_secs(17);

/// Bounded wait for active connections in `run_accept_loop` (`> CONN_DRAIN_TIMEOUT`).
const ACCEPT_DRAIN_TIMEOUT: Duration = Duration::from_secs(18);

/// Bounded wait for the accept loop in `McpBridgeServer::stop` (`> ACCEPT_DRAIN_TIMEOUT`).
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

fn bridge_tempdir_base(env_temp: &Path) -> &Path {
    if env_temp.is_absolute()
        && env_temp.as_os_str().len() + TEMPDIR_SUFFIX_LEN <= MAX_UNIX_SOCKET_LEN
    {
        env_temp
    } else {
        Path::new("/tmp")
    }
}

/// Immutable MCP manifest served without acquiring the runtime mutex, so `initialize`,
/// `notifications/initialized`, `ping`, and `tools/list` never block behind an in-flight
/// `tools/call` or `ask_person` approval.
#[derive(Debug, Clone)]
pub struct BridgeManifest {
    pub tools: Vec<Value>,
    pub instructions: Option<String>,
}

/// Mutable bridge runtime protected by an async mutex, separated from `BridgeManifest`.
struct BridgeState {
    toolbox: Toolbox,
    plan_view: Option<PlanView>,
}

struct BridgeRuntime {
    engine: Arc<Engine>,
    conv: String,
    run: String,
    cfg: Option<Config>,
    cancel: CancellationToken,
    state: Mutex<Option<BridgeState>>,
    tool_calls: AtomicU64,
    /// Calls to tools that didn't declare `readOnlyHint: true` (unknown tools count).
    write_calls: AtomicU64,
}

/// Unix-socket MCP bridge server active for a single subscription agent turn.
pub struct McpBridgeServer {
    tempdir: Option<TempDir>,
    socket_path: PathBuf,
    stop_token: CancellationToken,
    bridge_cancel: CancellationToken,
    accept_task: Option<JoinHandle<()>>,
    runtime: Arc<BridgeRuntime>,
}

fn format_instructions(map: &BTreeMap<String, String>) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    let joined = map
        .iter()
        .map(|(k, v)| format!("{k}: {}", v.trim()))
        .collect::<Vec<_>>()
        .join("\n\n");
    (!joined.is_empty()).then_some(joined)
}

impl McpBridgeServer {
    /// Start the Unix-socket MCP bridge server, moving `toolbox` into the bridge runtime.
    /// On error, `toolbox` is left untouched for the caller to clean up.
    pub fn start(
        engine: Arc<Engine>,
        conv: String,
        run: String,
        toolbox: &mut Toolbox,
        plan_view: Option<PlanView>,
        cfg: Option<Config>,
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        let env_tmp = std::env::temp_dir();
        let base_dir = bridge_tempdir_base(&env_tmp);
        let tempdir = tempfile::Builder::new()
            .prefix("plm-")
            .tempdir_in(base_dir)
            .map_err(|e| format!("failed to create mcp bridge tempdir: {e}"))?;
        // 0700: exeat bind-mounts the socket file itself into the container, so the
        // container never traverses this host dir. Other local users cannot reach b.sock
        // (#101, Bosun review on PR #102).
        std::fs::set_permissions(tempdir.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to chmod mcp bridge tempdir: {e}"))?;

        let socket_path = tempdir.path().join(SOCKET_FILENAME);
        if socket_path.as_os_str().len() > MAX_UNIX_SOCKET_LEN {
            return Err(format!(
                "mcp bridge socket path exceeds {MAX_UNIX_SOCKET_LEN} bytes: {}",
                socket_path.display()
            ));
        }

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed to bind mcp bridge socket {}: {e}",
                socket_path.display()
            )
        })?;
        // 0666 is required on macOS: Apple `container` (exeat's backend) presents the
        // bind-mounted socket as owned by root inside the VM, and the sandbox runs as uid
        // 65534, so a 0600 socket is refused with EACCES (verified live with Apple
        // container 1.7.1 and exeat-agy:local). Host-side access is still limited to this
        // user by the 0700 directory, and every accepted connection is checked against the
        // peer uid in the accept loop (Bosun review on PR #102).
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666)).map_err(
            |e| {
                format!(
                    "failed to chmod 0666 mcp bridge socket {}: {e}",
                    socket_path.display()
                )
            },
        )?;

        let manifest = Arc::new(BridgeManifest {
            tools: toolbox.mcp_tool_defs(),
            instructions: format_instructions(&toolbox.instructions),
        });
        let moved_tb = std::mem::replace(toolbox, Toolbox::empty());
        let stop_token = CancellationToken::new();
        let bridge_cancel = cancel.child_token();
        let runtime = Arc::new(BridgeRuntime {
            engine,
            conv,
            run,
            cfg,
            cancel: bridge_cancel.clone(),
            state: Mutex::new(Some(BridgeState {
                toolbox: moved_tb,
                plan_view,
            })),
            tool_calls: AtomicU64::new(0),
            write_calls: AtomicU64::new(0),
        });

        let accept_task = tokio::spawn(run_accept_loop(
            listener,
            manifest,
            Arc::clone(&runtime),
            stop_token.clone(),
        ));

        Ok(Self {
            tempdir: Some(tempdir),
            socket_path,
            stop_token,
            bridge_cancel,
            accept_task: Some(accept_task),
            runtime,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// How many calls so far went to a tool that may write (no `readOnlyHint: true`).
    pub fn write_calls(&self) -> u64 {
        self.runtime.write_calls.load(Ordering::Relaxed)
    }

    /// Stop the accept loop, drain active handlers cleanly (bounded), recover `(Toolbox,
    /// tool_calls)`, and remove the temporary socket directory.
    pub async fn stop(mut self) -> (Toolbox, u64, u64) {
        self.stop_token.cancel();
        self.bridge_cancel.cancel();

        if let Some(mut task) = self.accept_task.take() {
            if tokio::time::timeout(STOP_DRAIN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }

        let toolbox = {
            let mut guard = self.runtime.state.lock().await;
            guard
                .take()
                .map(|st| st.toolbox)
                .unwrap_or_else(Toolbox::empty)
        };
        let tool_calls = self.runtime.tool_calls.load(Ordering::Relaxed);
        let write_calls = self.runtime.write_calls.load(Ordering::Relaxed);
        let _ = self.tempdir.take();
        (toolbox, tool_calls, write_calls)
    }
}

impl Drop for McpBridgeServer {
    fn drop(&mut self) {
        self.stop_token.cancel();
        self.bridge_cancel.cancel();
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        let _ = self.tempdir.take();
    }
}

/// Whether the connecting peer runs as this user. Apple `container` forwards connections
/// from the sandbox (uid 65534 inside the VM) as the host user that owns the VM, so the
/// owner uid is the expected peer there; any other local uid is refused. A peer whose
/// credentials cannot be read is refused.
fn peer_is_allowed(stream: &UnixStream) -> bool {
    match stream.peer_cred() {
        Ok(cred) => cred.uid() == unsafe { libc::geteuid() },
        Err(_) => false,
    }
}

async fn run_accept_loop(
    listener: UnixListener,
    manifest: Arc<BridgeManifest>,
    runtime: Arc<BridgeRuntime>,
    stop_token: CancellationToken,
) {
    let mut conns: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop_token.cancelled() => break,
            res = listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        if !peer_is_allowed(&stream) {
                            drop(stream);
                            continue;
                        }
                        let m = Arc::clone(&manifest);
                        let r = Arc::clone(&runtime);
                        let s = stop_token.clone();
                        conns.spawn(handle_connection(stream, m, r, s));
                    }
                    Err(_) => break,
                }
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }

    let drain = async { while conns.join_next().await.is_some() {} };
    if tokio::time::timeout(ACCEPT_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        conns.abort_all();
    }
}

async fn write_json_line(writer: &Arc<Mutex<OwnedWriteHalf>>, msg: &Value) -> bool {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = writer.lock().await;
    if w.write_all(line.as_bytes()).await.is_err() {
        return false;
    }
    w.flush().await.is_ok()
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

async fn handle_connection(
    stream: UnixStream,
    manifest: Arc<BridgeManifest>,
    runtime: Arc<BridgeRuntime>,
    stop_token: CancellationToken,
) {
    let (read_half, write_half) = stream.into_split();
    let writer = Arc::new(Mutex::new(write_half));
    let mut lines = BufReader::new(read_half).lines();
    let mut req_tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            _ = stop_token.cancelled() => break,
            Some(_) = req_tasks.join_next(), if !req_tasks.is_empty() => {}
            line_res = lines.next_line() => {
                let line = match line_res {
                    Ok(Some(l)) => l,
                    Ok(None) | Err(_) => break,
                };
                if line.trim().is_empty() {
                    continue;
                }
                let req: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = write_json_line(&writer, &jsonrpc_err(Value::Null, -32700, format!("parse error: {e}"))).await;
                        continue;
                    }
                };
                let Some(obj) = req.as_object() else {
                    let _ = write_json_line(&writer, &jsonrpc_err(Value::Null, -32600, "invalid request")).await;
                    continue;
                };
                let id = obj.get("id").cloned();
                let Some(method) = obj.get("method").and_then(Value::as_str) else {
                    if let Some(id) = id {
                        let _ = write_json_line(&writer, &jsonrpc_err(id, -32600, "missing method")).await;
                    }
                    continue;
                };

                // Notifications (no `id`) and `notifications/initialized` produce no response.
                if method == "notifications/initialized" || id.is_none() {
                    continue;
                }
                let id = id.expect("checked is_some above");

                match method {
                    "initialize" => {
                        let proto = obj
                            .get("params")
                            .and_then(|p| p.get("protocolVersion"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(crate::mcp::PROTOCOL);
                        let mut result = json!({
                            "protocolVersion": proto,
                            "capabilities": { "tools": {} },
                            "serverInfo": {
                                "name": "planloop",
                                "version": env!("CARGO_PKG_VERSION"),
                            },
                        });
                        if let Some(instr) = &manifest.instructions {
                            result["instructions"] = json!(instr);
                        }
                        let _ = write_json_line(&writer, &jsonrpc_ok(id, result)).await;
                    }
                    "ping" => {
                        let _ = write_json_line(&writer, &jsonrpc_ok(id, json!({}))).await;
                    }
                    "tools/list" => {
                        let _ = write_json_line(
                            &writer,
                            &jsonrpc_ok(id, json!({ "tools": manifest.tools })),
                        )
                        .await;
                    }
                    "tools/call" => {
                        let Some(params) = obj.get("params").and_then(Value::as_object) else {
                            let _ = write_json_line(
                                &writer,
                                &jsonrpc_err(id, -32602, "invalid params: params must be an object"),
                            )
                            .await;
                            continue;
                        };
                        let Some(name) = params
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        else {
                            let _ = write_json_line(
                                &writer,
                                &jsonrpc_err(id, -32602, "invalid params: name must be a non-empty string"),
                            )
                            .await;
                            continue;
                        };
                        let arguments = match params.get("arguments") {
                            None | Some(Value::Null) => json!({}),
                            Some(v) if v.is_object() => v.clone(),
                            Some(_) => {
                                let _ = write_json_line(
                                    &writer,
                                    &jsonrpc_err(id, -32602, "invalid params: arguments must be an object"),
                                )
                                .await;
                                continue;
                            }
                        };

                        let call = model::ToolCall {
                            name: name.to_string(),
                            arguments: arguments.to_string(),
                        };
                        let rt = Arc::clone(&runtime);
                        let wr = Arc::clone(&writer);
                        req_tasks.spawn(async move {
                            let tc = new_id("tc_");
                            let (result_text, ok) = {
                                let mut guard = tokio::select! {
                                    biased;
                                    _ = rt.cancel.cancelled() => {
                                        let resp = jsonrpc_ok(
                                            id,
                                            json!({
                                                "content": [{ "type": "text", "text": "Error: cancelled" }],
                                                "isError": true,
                                            }),
                                        );
                                        let _ = write_json_line(&wr, &resp).await;
                                        return;
                                    }
                                    guard = rt.state.lock() => guard,
                                };
                                if rt.cancel.is_cancelled() {
                                    ("Error: cancelled".to_string(), false)
                                } else if let Some(st) = guard.as_mut() {
                                    rt.tool_calls.fetch_add(1, Ordering::Relaxed);
                                    let may_write_files = st
                                        .toolbox
                                        .resolve(&call.name)
                                        .is_some_and(|d| FILE_WRITE_TOOLS.contains(&d.as_str()));
                                    let result = rt
                                        .engine
                                        .exec_bridged_tool(
                                            &rt.conv,
                                            &rt.run,
                                            &tc,
                                            &call,
                                            &mut st.toolbox,
                                            rt.cfg.as_ref(),
                                            st.plan_view.as_mut(),
                                            &rt.cancel,
                                        )
                                        .await;
                                    // Only a write that succeeded: a denied, refused or failed
                                    // call changed nothing.
                                    if may_write_files && result.1 {
                                        rt.write_calls.fetch_add(1, Ordering::Relaxed);
                                    }
                                    result
                                } else {
                                    ("Error: MCP bridge is closed.".to_string(), false)
                                }
                            };
                            let resp = jsonrpc_ok(
                                id,
                                json!({
                                    "content": [{ "type": "text", "text": result_text }],
                                    "isError": !ok,
                                }),
                            );
                            let _ = write_json_line(&wr, &resp).await;
                        });
                    }
                    _ => {
                        let _ = write_json_line(
                            &writer,
                            &jsonrpc_err(id, -32601, format!("method not found: {method}")),
                        )
                        .await;
                    }
                }
            }
        }
    }

    let drain = async { while req_tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(CONN_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        req_tasks.abort_all();
    }
}

/// Relay newline-delimited JSON-RPC 2.0 between stdio and `socket`.
/// Never writes anything except relayed frames to stdout. Exits cleanly on EOF.
pub async fn run_stdio_bridge(socket: &Path) -> Result<(), String> {
    if !socket.is_absolute() {
        return Err(format!(
            "mcp-bridge socket path must be absolute: {}",
            socket.display()
        ));
    }
    let stream = UnixStream::connect(socket).await.map_err(|e| {
        format!(
            "cannot connect to mcp bridge socket {}: {}",
            socket.display(),
            redact_secrets(&e.to_string())
        )
    })?;
    let (mut sock_read, mut sock_write) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let mut in_task = tokio::spawn(async move {
        let res = tokio::io::copy(&mut stdin, &mut sock_write).await;
        let _ = sock_write.shutdown().await;
        res
    });
    let mut out_task = tokio::spawn(async move {
        let res = tokio::io::copy(&mut sock_read, &mut stdout).await;
        let _ = stdout.flush().await;
        res
    });

    tokio::select! {
        r = &mut out_task => {
            in_task.abort();
            match r {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(format!("socket/stdout relay error: {e}")),
                Err(e) => Err(format!("relay task failed: {e}")),
            }
        }
        r = &mut in_task => {
            match r {
                Ok(Ok(_)) => match out_task.await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(format!("socket/stdout relay error: {e}")),
                    Err(e) => Err(format!("relay task failed: {e}")),
                },
                Ok(Err(e)) => {
                    out_task.abort();
                    Err(format!("stdin/socket relay error: {e}"))
                }
                Err(e) => {
                    out_task.abort();
                    Err(format!("relay task failed: {e}"))
                }
            }
        }
    }
}

/// Resolve the `planloopd` binary path used by MCP client configurations.
/// Checks `PLANLOOP_MCP_BRIDGE_BIN` (must be an absolute executable path) if set, otherwise
/// canonicalizes `std::env::current_exe()`.
pub fn resolve_bridge_binary() -> Result<PathBuf, String> {
    resolve_bridge_binary_from(std::env::var_os(BRIDGE_BIN_ENV).as_deref())
}

fn resolve_bridge_binary_from(override_val: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(raw) = override_val {
        let p = PathBuf::from(raw);
        if !p.is_absolute() {
            return Err(format!(
                "{BRIDGE_BIN_ENV} must be an absolute path: {}",
                p.display()
            ));
        }
        let canon = std::fs::canonicalize(&p)
            .map_err(|e| format!("cannot resolve {BRIDGE_BIN_ENV} ({}): {e}", p.display()))?;
        let meta = std::fs::metadata(&canon)
            .map_err(|e| format!("cannot stat {BRIDGE_BIN_ENV} ({}): {e}", canon.display()))?;
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            return Err(format!(
                "{BRIDGE_BIN_ENV} is not an executable file: {}",
                canon.display()
            ));
        }
        return Ok(canon);
    }
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
    std::fs::canonicalize(&exe).map_err(|e| {
        format!(
            "cannot canonicalize current executable ({}): {e}",
            exe.display()
        )
    })
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("path {} has no parent", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp = dir.join(format!(".{name}.{}.tmp", ulid::Ulid::new()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(format!("{} exists and is not a directory", dir.display()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot set permissions on {}: {e}", dir.display()))
        }
        Err(e) => Err(format!("cannot inspect {}: {e}", dir.display())),
    }
}

/// Extra time past `tools.approval_timeout_secs` a bridged CLI should keep waiting on one
/// MCP tool call, so an approval answered just before it expires still gets its result back
/// and the tool itself has time to run.
pub const BRIDGED_TOOL_TIMEOUT_MARGIN: Duration = Duration::from_secs(900);

/// Per-call MCP tool timeout for bridged subscription CLIs: the configured approval timeout
/// plus `BRIDGED_TOOL_TIMEOUT_MARGIN`. Without it, Codex (default 300s per tool call) and
/// Claude Code (default 30 min idle timeout for stdio servers) cut off calls that are still
/// waiting for a person to answer.
pub fn bridged_tool_timeout(approval_timeout: Duration) -> Duration {
    approval_timeout.saturating_add(BRIDGED_TOOL_TIMEOUT_MARGIN)
}

/// Claude Code per-server `timeout` in milliseconds: a hard wall-clock limit per call that
/// also raises the stdio idle timeout to at least this value (Claude Code 2.1.325; progress
/// notifications do not extend the hard limit, so an explicit timeout is the reliable fix).
fn claude_timeout_ms(tool_timeout: Duration) -> u64 {
    u64::try_from(tool_timeout.as_millis()).unwrap_or(u64::MAX)
}

fn mcp_server_entry(bin: &Path, socket: &Path) -> Value {
    json!({
        "command": bin.to_string_lossy(),
        "args": ["mcp-bridge", "--socket", socket.to_string_lossy()],
    })
}

/// Claude Code stdio server entry with the per-server `timeout` (milliseconds).
fn claude_mcp_server_entry(command: &str, args: Value, tool_timeout: Duration) -> Value {
    json!({
        "command": command,
        "args": args,
        "timeout": claude_timeout_ms(tool_timeout),
    })
}

/// RAII guard that registers `mcpServers.planloop` in `<home>/.gemini/config/mcp_config.json`
/// while preserving all existing servers and top-level keys, and restores exact prior bytes
/// (or removes the file if newly created) on drop.
pub struct AgyMcpConfigGuard {
    path: PathBuf,
    previous: Option<Vec<u8>>,
}

impl AgyMcpConfigGuard {
    pub fn install(home: &Path, bin: &Path, socket: &Path) -> Result<Self, String> {
        let gemini_dir = home.join(".gemini");
        let config_dir = gemini_dir.join("config");
        ensure_dir_0700(&gemini_dir)?;
        ensure_dir_0700(&config_dir)?;

        let path = config_dir.join("mcp_config.json");
        let previous = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut f) => {
                let meta = f
                    .metadata()
                    .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
                if !meta.is_file() {
                    return Err(format!(
                        "{} exists and is not a regular file",
                        path.display()
                    ));
                }
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                Some(bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };

        let mut root = match &previous {
            // Antigravity CLI initializes ~/.gemini/config/mcp_config.json as an empty 0-byte file
            // when no MCP servers are configured yet; treat empty/whitespace-only as {} and still
            // restore the exact original bytes on drop.
            Some(bytes) if bytes.iter().all(|b| b.is_ascii_whitespace()) => json!({}),
            Some(bytes) => {
                let v: Value = serde_json::from_slice(bytes)
                    .map_err(|e| format!("refusing to modify malformed {}: {e}", path.display()))?;
                if !v.is_object() {
                    return Err(format!(
                        "refusing to modify {}: top-level JSON must be an object",
                        path.display()
                    ));
                }
                v
            }
            None => json!({}),
        };

        let root_obj = root
            .as_object_mut()
            .ok_or_else(|| format!("{} top-level JSON must be an object", path.display()))?;
        match root_obj.get("mcpServers") {
            None | Some(Value::Object(_)) => {}
            Some(_) => {
                return Err(format!(
                    "refusing to modify {}: mcpServers must be a JSON object",
                    path.display()
                ));
            }
        }
        let servers = root_obj
            .entry("mcpServers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| "mcpServers must be an object".to_string())?;
        servers.insert("planloop".to_string(), mcp_server_entry(bin, socket));

        let serialized = serde_json::to_vec_pretty(&root)
            .map_err(|e| format!("failed to serialize mcp_config.json: {e}"))?;
        write_atomic_0600(&path, &serialized)?;

        Ok(Self { path, previous })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgyMcpConfigGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(bytes) => {
                let _ = write_atomic_0600(&self.path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Temporary 0600 lockdown settings file inside a 0700 tempdir for non-write `agy` turns,
/// permitting `mcp(planloop/*)` only when `allow_planloop_mcp` is true and denying all shell
/// commands (`command(*)`).
pub struct AgyLockdownSettings {
    _dir: TempDir,
    path: PathBuf,
}

impl AgyLockdownSettings {
    pub fn new(allow_planloop_mcp: bool) -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("plm-agy-")
            .tempdir_in(std::env::temp_dir())
            .map_err(|e| format!("failed to create agy lockdown tempdir: {e}"))?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to chmod agy lockdown tempdir: {e}"))?;
        let path = dir.path().join("settings.json");
        let allow: Vec<&str> = if allow_planloop_mcp {
            vec!["mcp(planloop/*)"]
        } else {
            Vec::new()
        };
        let payload = json!({
            "toolPermission": "strict",
            "permissions": {
                "allow": allow,
                "deny": ["command(*)"],
            },
        });
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize agy lockdown settings: {e}"))?;
        write_atomic_0600(&path, &bytes)?;
        Ok(Self { _dir: dir, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn write_mcp_servers_tempdir(
    bin: &Path,
    socket: &Path,
    claude_tool_timeout: Option<Duration>,
) -> Result<(TempDir, PathBuf), String> {
    let dir = tempfile::Builder::new()
        .prefix("plm-cli-")
        .tempdir_in(std::env::temp_dir())
        .map_err(|e| format!("failed to create cli mcp tempdir: {e}"))?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed to chmod cli mcp tempdir: {e}"))?;
    let path = dir.path().join("mcp.json");
    let entry = match claude_tool_timeout {
        Some(t) => claude_mcp_server_entry(
            &bin.to_string_lossy(),
            json!(["mcp-bridge", "--socket", socket.to_string_lossy()]),
            t,
        ),
        None => mcp_server_entry(bin, socket),
    };
    let payload = json!({
        "mcpServers": {
            "planloop": entry,
        },
    });
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| format!("failed to serialize cli mcp config: {e}"))?;
    write_atomic_0600(&path, &bytes)?;
    Ok((dir, path))
}

/// RAII temporary MCP config for Claude Code (`--mcp-config <path>`, plus
/// `--strict-mcp-config` when `mode == SubscriptionAgentMode::Default`).
pub struct ClaudeMcpConfigGuard {
    _dir: TempDir,
    path: PathBuf,
    strict: bool,
}

impl ClaudeMcpConfigGuard {
    pub fn new(
        bin: &Path,
        socket: &Path,
        mode: SubscriptionAgentMode,
        tool_timeout: Duration,
    ) -> Result<Self, String> {
        let (dir, path) = write_mcp_servers_tempdir(bin, socket, Some(tool_timeout))?;
        Ok(Self {
            _dir: dir,
            path,
            strict: mode == SubscriptionAgentMode::Default,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn args(&self) -> Vec<String> {
        let mut out = vec![
            "--mcp-config".to_string(),
            self.path.to_string_lossy().into_owned(),
        ];
        if self.strict {
            out.push("--strict-mcp-config".to_string());
        }
        out.extend(claude_allow_bridge_args());
        out
    }
}

/// Lets Claude Code call every tool of the `planloop` server. Headless Claude Code refuses an MCP
/// tool that no rule allows, read-only ones too, and has nobody to ask (planloop#141). This
/// approves nothing by itself: planloopd checks each call against its own approval policy when
/// it arrives (`Engine::exec_bridged_tool`) and asks the person where that says so. A second
/// `--allowedTools` adds to the first.
fn claude_allow_bridge_args() -> [String; 2] {
    ["--allowedTools".to_string(), "mcp__planloop".to_string()]
}

/// Escape `s` as a TOML basic string (`"..."`).
pub fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) <= 0x1F || (c as u32) == 0x7F => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// CLI `-c` overrides wiring Codex to the `planloop` MCP bridge.
pub fn codex_mcp_args(bin: &Path, socket: &Path, tool_timeout: Duration) -> Vec<String> {
    let bin_toml = toml_basic_string(&bin.to_string_lossy());
    let sock_toml = toml_basic_string(&socket.to_string_lossy());
    vec![
        "-c".to_string(),
        format!("mcp_servers.planloop.command={bin_toml}"),
        "-c".to_string(),
        format!("mcp_servers.planloop.args=[\"mcp-bridge\",\"--socket\",{sock_toml}]"),
        "-c".to_string(),
        format!(
            "mcp_servers.planloop.tool_timeout_sec={}",
            tool_timeout.as_secs().max(1)
        ),
    ]
}

/// RAII temporary MCP config for Grok Build (`--mcp-config <path>`).
pub struct GrokMcpConfigGuard {
    _dir: TempDir,
    path: PathBuf,
}

impl GrokMcpConfigGuard {
    pub fn new(bin: &Path, socket: &Path) -> Result<Self, String> {
        let (dir, path) = write_mcp_servers_tempdir(bin, socket, None)?;
        Ok(Self { _dir: dir, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn args(&self) -> Vec<String> {
        vec![
            "--mcp-config".to_string(),
            self.path.to_string_lossy().into_owned(),
        ]
    }
}

/// In-container directory where the per-turn Claude MCP config is mounted read-only.
pub const CONTAINER_MCP_CONFIG_DIR: &str = "/run/planloop-mcp";
/// In-container path of the Claude MCP config file.
pub const CONTAINER_CLAUDE_MCP_CONFIG: &str = "/run/planloop-mcp/claude-mcp.json";
/// Linux stdio-to-Unix-socket relay baked into exeat's agent images.
pub const CONTAINER_MCP_RELAY: &str = "/usr/local/bin/exeat-mcp-relay";
/// In-container path of the mounted bridge socket.
pub const CONTAINER_MCP_BRIDGE_SOCK: &str = "/run/exeat/mcp-bridge.sock";

/// Per-turn `claude-mcp.json` for containerized subscription `claude` (#101). The file points
/// Claude Code at exeat's in-container relay, never at the host `planloopd` binary (which is
/// Mach-O on macOS and cannot run inside the Linux container). The directory is mounted
/// read-only at `/run/planloop-mcp`.
pub struct ContainerClaudeMcpConfig {
    dir: TempDir,
    strict: bool,
}

impl ContainerClaudeMcpConfig {
    pub fn new(mode: SubscriptionAgentMode, tool_timeout: Duration) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix("plm-claude-")
            .tempdir_in(std::env::temp_dir())
            .map_err(|e| format!("failed to create claude mcp config tempdir: {e}"))?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to chmod claude mcp config tempdir: {e}"))?;
        let payload = json!({
            "mcpServers": {
                "planloop": claude_mcp_server_entry(
                    CONTAINER_MCP_RELAY,
                    json!(["--socket", CONTAINER_MCP_BRIDGE_SOCK]),
                    tool_timeout,
                ),
            },
        });
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize claude-mcp.json: {e}"))?;
        let path = dir.path().join("claude-mcp.json");
        std::fs::write(&path, &bytes)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("failed to chmod {}: {e}", path.display()))?;
        Ok(Self {
            dir,
            strict: mode == SubscriptionAgentMode::Default,
        })
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn args(&self) -> Vec<String> {
        let mut out = vec![
            "--mcp-config".to_string(),
            CONTAINER_CLAUDE_MCP_CONFIG.to_string(),
        ];
        if self.strict {
            out.push("--strict-mcp-config".to_string());
        }
        out.extend(claude_allow_bridge_args());
        out
    }
}

/// Unified per-CLI MCP bridge flag & guard holder for exeat-managed subscription CLIs.
/// Returns `None` for unsupported CLIs so text directives remain the fallback.
pub enum CliMcpConfig {
    Claude(ClaudeMcpConfigGuard),
    Codex(Vec<String>),
    Grok(GrokMcpConfigGuard),
}

impl CliMcpConfig {
    pub fn is_supported(agent: &str) -> bool {
        matches!(agent, "claude" | "codex" | "grok")
    }

    pub fn build(
        agent: &str,
        bin: &Path,
        socket: &Path,
        mode: SubscriptionAgentMode,
        tool_timeout: Duration,
    ) -> Result<Option<Self>, String> {
        match agent {
            "claude" => Ok(Some(Self::Claude(ClaudeMcpConfigGuard::new(
                bin,
                socket,
                mode,
                tool_timeout,
            )?))),
            "codex" => Ok(Some(Self::Codex(codex_mcp_args(bin, socket, tool_timeout)))),
            "grok" => Ok(Some(Self::Grok(GrokMcpConfigGuard::new(bin, socket)?))),
            _ => Ok(None),
        }
    }

    pub fn args(&self) -> Vec<String> {
        match self {
            Self::Claude(g) => g.args(),
            Self::Codex(a) => a.clone(),
            Self::Grok(g) => g.args(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn claude_mcp_config_guard_modes_and_cleanup() {
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-abc/bridge.sock");

        let default_guard = ClaudeMcpConfigGuard::new(
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800)),
        )
        .unwrap();
        let default_path = default_guard.path().to_path_buf();
        assert_eq!(mode_of(&default_path), 0o600);
        assert_eq!(
            default_guard.args(),
            vec![
                "--mcp-config".to_string(),
                default_path.to_string_lossy().into_owned(),
                "--strict-mcp-config".to_string(),
                "--allowedTools".to_string(),
                "mcp__planloop".to_string(),
            ]
        );
        let parsed: Value = serde_json::from_slice(&std::fs::read(&default_path).unwrap()).unwrap();
        assert_eq!(
            parsed,
            json!({
                "mcpServers": {
                    "planloop": {
                        "command": "/usr/local/bin/planloopd",
                        "args": ["mcp-bridge", "--socket", "/tmp/plm-abc/bridge.sock"],
                        "timeout": 2_700_000,
                    }
                }
            })
        );
        drop(default_guard);
        assert!(!default_path.exists());

        let coding_guard = ClaudeMcpConfigGuard::new(
            bin,
            sock,
            SubscriptionAgentMode::CodingWrite,
            bridged_tool_timeout(Duration::from_secs(1800)),
        )
        .unwrap();
        assert_eq!(
            coding_guard.args(),
            vec![
                "--mcp-config".to_string(),
                coding_guard.path().to_string_lossy().into_owned(),
                "--allowedTools".to_string(),
                "mcp__planloop".to_string(),
            ]
        );

        // A single-artifact turn is a writing turn: non-strict, like CodingWrite.
        let artifact_guard = ClaudeMcpConfigGuard::new(
            bin,
            sock,
            SubscriptionAgentMode::ArtifactWrite,
            bridged_tool_timeout(Duration::from_secs(1800)),
        )
        .unwrap();
        assert_eq!(
            artifact_guard.args(),
            vec![
                "--mcp-config".to_string(),
                artifact_guard.path().to_string_lossy().into_owned(),
                "--allowedTools".to_string(),
                "mcp__planloop".to_string(),
            ]
        );
    }

    #[test]
    fn codex_mcp_args_escapes_toml_basic_strings() {
        let bin = Path::new("/opt/my \"bin\"\\planloopd");
        let sock = Path::new("/tmp/dir with spaces\t1/bridge.sock");
        let args = codex_mcp_args(bin, sock, bridged_tool_timeout(Duration::from_secs(1800)));
        assert_eq!(args.len(), 6);
        assert_eq!(args[0], "-c");
        assert_eq!(
            args[1],
            r#"mcp_servers.planloop.command="/opt/my \"bin\"\\planloopd""#
        );
        assert_eq!(args[2], "-c");
        assert_eq!(
            args[3],
            r#"mcp_servers.planloop.args=["mcp-bridge","--socket","/tmp/dir with spaces\t1/bridge.sock"]"#
        );
        assert_eq!(args[4], "-c");
        assert_eq!(args[5], "mcp_servers.planloop.tool_timeout_sec=2700");
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn codex_tool_timeout_arg(args: &[String]) -> u64 {
        let i = args
            .iter()
            .position(|a| a.starts_with("mcp_servers.planloop.tool_timeout_sec="))
            .expect("codex tool_timeout_sec override");
        args[i]
            .trim_start_matches("mcp_servers.planloop.tool_timeout_sec=")
            .parse()
            .unwrap()
    }

    #[test]
    fn bosun_review_bridged_cli_tool_timeouts_cover_approval_timeout_plus_margin() {
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-abc/bridge.sock");
        for approval_secs in [1800u64, 7200, 86_400] {
            let approval = Duration::from_secs(approval_secs);
            let t = bridged_tool_timeout(approval);
            assert!(t >= approval + Duration::from_secs(60), "{approval_secs}");
            let want_secs = approval_secs + BRIDGED_TOOL_TIMEOUT_MARGIN.as_secs();

            // Host Claude Code: per-server "timeout" in milliseconds.
            let claude =
                ClaudeMcpConfigGuard::new(bin, sock, SubscriptionAgentMode::Default, t).unwrap();
            let v = read_json(claude.path());
            let ms = v["mcpServers"]["planloop"]["timeout"].as_u64().unwrap();
            assert_eq!(ms, want_secs * 1000);
            assert!(ms >= (approval_secs + 60) * 1000);

            // Container Claude Code: the mounted claude-mcp.json.
            let container =
                ContainerClaudeMcpConfig::new(SubscriptionAgentMode::Default, t).unwrap();
            let v = read_json(&container.dir().join("claude-mcp.json"));
            assert_eq!(
                v["mcpServers"]["planloop"]["timeout"].as_u64().unwrap(),
                want_secs * 1000
            );
            assert_eq!(
                v["mcpServers"]["planloop"]["command"],
                json!(CONTAINER_MCP_RELAY)
            );

            // Codex: tool_timeout_sec in seconds, through CliMcpConfig too.
            assert_eq!(
                codex_tool_timeout_arg(&codex_mcp_args(bin, sock, t)),
                want_secs
            );
            let built = CliMcpConfig::build("codex", bin, sock, SubscriptionAgentMode::Default, t)
                .unwrap()
                .unwrap();
            assert_eq!(codex_tool_timeout_arg(&built.args()), want_secs);
            let built = CliMcpConfig::build("claude", bin, sock, SubscriptionAgentMode::Default, t)
                .unwrap()
                .unwrap();
            let CliMcpConfig::Claude(g) = &built else {
                panic!("claude config expected");
            };
            assert_eq!(
                read_json(g.path())["mcpServers"]["planloop"]["timeout"]
                    .as_u64()
                    .unwrap(),
                want_secs * 1000
            );
        }
        // Defaults: 1800s approval -> 2700s, above Codex's 300s and Claude's 30 min idle.
        assert_eq!(
            bridged_tool_timeout(Duration::from_secs(
                crate::config::DEFAULT_APPROVAL_TIMEOUT_SECS
            )),
            Duration::from_secs(2700)
        );
    }

    async fn wait_for_pending(engine: &Engine) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let list = engine.list_approvals().await;
                if let Some(id) = list["approvals"][0]["id"].as_str() {
                    return id.to_string();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pending approval")
    }

    async fn ask_bridge(approval_secs: u64) -> (tempfile::TempDir, Arc<Engine>, McpBridgeServer) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(crate::paths::Paths::under(dir.path())).unwrap();
        let cfg: Config = serde_yaml_ng::from_str(&format!(
            "schema: 1\nmodels:\n  default: local/qwen3\n  aliases:\n    local/qwen3: {{ base_url: \"http://127.0.0.1:11434/v1\", model: qwen3 }}\ntools:\n  approval_timeout_secs: {approval_secs}\n"
        ))
        .unwrap();
        let mut tb = Toolbox::named(&[("user__ask", crate::tools::USER_ASK)]);
        let server = McpBridgeServer::start(
            Arc::clone(&engine),
            "conv_01ABCD".to_string(),
            "run_01ABCE".to_string(),
            &mut tb,
            None,
            Some(cfg),
            CancellationToken::new(),
        )
        .unwrap();
        (dir, engine, server)
    }

    async fn send_ask(write_half: &mut tokio::net::unix::OwnedWriteHalf) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "user__ask", "arguments": { "question": "Ship it?" } }
        });
        write_half
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        write_half.flush().await.unwrap();
    }

    #[tokio::test]
    async fn bosun_review_bridged_call_waiting_on_approval_resolves_when_answered() {
        let (_dir, engine, server) = ask_bridge(4).await;
        let stream = UnixStream::connect(server.socket_path()).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        send_ask(&mut write_half).await;
        let id = wait_for_pending(&engine).await;

        // Still waiting well into the approval window: nothing cut the call off.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let list = engine.list_approvals().await;
        assert_eq!(list["approvals"][0]["id"], json!(id), "{list}");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), lines.next_line())
                .await
                .is_err(),
            "no response before the person answers"
        );

        engine.answer_question(&id, "yes, ship it").await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("response after answer")
            .unwrap()
            .expect("bridge open");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["result"]["isError"], json!(false), "{v}");
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("yes, ship it"),
            "{v}"
        );
        assert!(engine.list_approvals().await["approvals"]
            .as_array()
            .unwrap()
            .is_empty());
        let _ = server.stop().await;
    }

    #[tokio::test]
    async fn bosun_review_bridged_cli_disconnect_mid_approval_cleans_pending_approval() {
        let (_dir, engine, server) = ask_bridge(1800).await;
        let stream = UnixStream::connect(server.socket_path()).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        send_ask(&mut write_half).await;
        let id = wait_for_pending(&engine).await;

        // The CLI goes away while the question is pending.
        drop(read_half);
        drop(write_half);

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let list = engine.list_approvals().await;
                if list["approvals"].as_array().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("pending approval cleaned up after the CLI disconnected");
        assert!(engine.answer_question(&id, "late").await.is_err());
        let _ = server.stop().await;
    }

    #[test]
    fn grok_mcp_config_guard_and_cli_mcp_config_fallback() {
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-xyz/bridge.sock");

        let grok = GrokMcpConfigGuard::new(bin, sock).unwrap();
        let grok_path = grok.path().to_path_buf();
        assert_eq!(mode_of(&grok_path), 0o600);
        assert_eq!(
            grok.args(),
            vec![
                "--mcp-config".to_string(),
                grok_path.to_string_lossy().into_owned(),
            ]
        );
        drop(grok);
        assert!(!grok_path.exists());

        assert!(CliMcpConfig::build(
            "claude",
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800))
        )
        .unwrap()
        .is_some());
        assert!(CliMcpConfig::build(
            "codex",
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800))
        )
        .unwrap()
        .is_some());
        assert!(CliMcpConfig::build(
            "grok",
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800))
        )
        .unwrap()
        .is_some());
        assert!(CliMcpConfig::build(
            "opencode",
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800))
        )
        .unwrap()
        .is_none());
        assert!(CliMcpConfig::build(
            "agy",
            bin,
            sock,
            SubscriptionAgentMode::Default,
            bridged_tool_timeout(Duration::from_secs(1800))
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn agy_mcp_config_guard_preserves_restores_deletes_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-1/bridge.sock");
        let cfg_path = home.join(".gemini/config/mcp_config.json");

        // 1. Newly created file is deleted on drop.
        {
            let guard = AgyMcpConfigGuard::install(home, bin, sock).unwrap();
            assert_eq!(guard.path(), cfg_path);
            assert_eq!(mode_of(&cfg_path), 0o600);
            assert_eq!(mode_of(&home.join(".gemini/config")), 0o700);
            let v: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
            assert_eq!(
                v["mcpServers"]["planloop"],
                json!({
                    "command": "/usr/local/bin/planloopd",
                    "args": ["mcp-bridge", "--socket", "/tmp/plm-1/bridge.sock"],
                })
            );
        }
        assert!(!cfg_path.exists());

        // 2. Existing file preserves other mcpServers & top-level keys, and restores exact bytes on drop.
        let original = br#"{"theme":"dark","mcpServers":{"existing":{"command":"/bin/true","args":["--ok"]}}}"#;
        std::fs::write(&cfg_path, original).unwrap();
        std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        {
            let _guard = AgyMcpConfigGuard::install(home, bin, sock).unwrap();
            assert_eq!(mode_of(&cfg_path), 0o600);
            let v: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
            assert_eq!(v["theme"], "dark");
            assert_eq!(v["mcpServers"]["existing"]["command"], "/bin/true");
            assert_eq!(
                v["mcpServers"]["planloop"]["args"],
                json!(["mcp-bridge", "--socket", "/tmp/plm-1/bridge.sock"])
            );
        }
        assert_eq!(std::fs::read(&cfg_path).unwrap(), original);
        assert_eq!(mode_of(&cfg_path), 0o600);

        // 3. Malformed existing JSON fails closed without clobbering.
        let broken = b"{ not valid json";
        std::fs::write(&cfg_path, broken).unwrap();
        assert!(AgyMcpConfigGuard::install(home, bin, sock).is_err());
        assert_eq!(std::fs::read(&cfg_path).unwrap(), broken);

        // 4. Non-object mcpServers fails closed without clobbering.
        let bad_servers = br#"{"mcpServers": "not-an-object"}"#;
        std::fs::write(&cfg_path, bad_servers).unwrap();
        assert!(AgyMcpConfigGuard::install(home, bin, sock).is_err());
        assert_eq!(std::fs::read(&cfg_path).unwrap(), bad_servers);
    }

    #[test]
    fn agy_lockdown_settings_permissions_content_and_cleanup() {
        let path = {
            let settings = AgyLockdownSettings::new(true).unwrap();
            let p = settings.path().to_path_buf();
            assert_eq!(mode_of(&p), 0o600);
            assert_eq!(mode_of(p.parent().unwrap()), 0o700);
            let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
            assert_eq!(
                v,
                json!({
                    "toolPermission": "strict",
                    "permissions": {
                        "allow": ["mcp(planloop/*)"],
                        "deny": ["command(*)"],
                    }
                })
            );
            p
        };
        assert!(!path.exists());
    }

    #[test]
    fn agy_lockdown_settings_without_mcp_bridge_sets_empty_allow_list() {
        let path = {
            let settings = AgyLockdownSettings::new(false).unwrap();
            let p = settings.path().to_path_buf();
            assert_eq!(mode_of(&p), 0o600);
            let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
            assert_eq!(
                v,
                json!({
                    "toolPermission": "strict",
                    "permissions": {
                        "allow": [],
                        "deny": ["command(*)"],
                    }
                })
            );
            p
        };
        assert!(!path.exists());
    }

    #[test]
    fn agy_mcp_config_guard_handles_empty_and_whitespace_files_and_restores_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let cfg_path = config_dir.join("mcp_config.json");
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-ws/b.sock");

        for original in [b"" as &[u8], b"   \n\t\r\n  "] {
            std::fs::write(&cfg_path, original).unwrap();
            {
                let _guard = AgyMcpConfigGuard::install(home, bin, sock).unwrap();
                let v: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
                assert_eq!(
                    v["mcpServers"]["planloop"],
                    json!({
                        "command": "/usr/local/bin/planloopd",
                        "args": ["mcp-bridge", "--socket", "/tmp/plm-ws/b.sock"],
                    })
                );
            }
            assert_eq!(std::fs::read(&cfg_path).unwrap(), original);
        }
    }

    #[test]
    fn agy_mcp_config_guard_rejects_non_object_top_level_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let cfg_path = config_dir.join("mcp_config.json");
        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-arr/b.sock");

        for raw in [b"[]" as &[u8], br#""x""#] {
            std::fs::write(&cfg_path, raw).unwrap();
            let err = AgyMcpConfigGuard::install(home, bin, sock)
                .err()
                .expect("non-object top-level JSON must be rejected");
            assert!(err.contains("top-level JSON must be an object"), "{err}");
            assert_eq!(std::fs::read(&cfg_path).unwrap(), raw);
        }
    }

    #[test]
    fn agy_mcp_config_guard_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let target = dir.path().join("real_target.json");
        std::fs::write(&target, br#"{"mcpServers":{}}"#).unwrap();
        let cfg_path = config_dir.join("mcp_config.json");
        std::os::unix::fs::symlink(&target, &cfg_path).unwrap();

        let bin = Path::new("/usr/local/bin/planloopd");
        let sock = Path::new("/tmp/plm-sym/b.sock");
        assert!(AgyMcpConfigGuard::install(home, bin, sock).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), br#"{"mcpServers":{}}"#);
        assert!(std::fs::symlink_metadata(&cfg_path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn bridge_tempdir_base_respects_sun_path_limit() {
        let short = Path::new("/tmp");
        assert_eq!(bridge_tempdir_base(short), short);

        // Exact boundary: 103 - 18 = 85 bytes fits; 86 bytes falls back to /tmp.
        let fit = format!(
            "/{}",
            "a".repeat(MAX_UNIX_SOCKET_LEN - TEMPDIR_SUFFIX_LEN - 1)
        );
        assert_eq!(fit.len() + TEMPDIR_SUFFIX_LEN, MAX_UNIX_SOCKET_LEN);
        assert_eq!(bridge_tempdir_base(Path::new(&fit)), Path::new(&fit));

        let too_long = format!("{fit}b");
        assert_eq!(bridge_tempdir_base(Path::new(&too_long)), Path::new("/tmp"));

        let mac_tmpdir = Path::new(
            "/var/folders/xx/very_long_macos_per_user_temp_directory_name_exceeding_sun_path_limit/T",
        );
        assert_eq!(bridge_tempdir_base(mac_tmpdir), Path::new("/tmp"));
    }

    #[test]
    fn bosun_review_only_file_writing_tools_count_as_writes() {
        // Notifications, questions to the person and reads never count; the tools that can
        // change files do.
        for t in [
            "user.notify",
            "user.ask",
            "user.show",
            "exeat.read",
            "exeat.glob",
        ] {
            assert!(!FILE_WRITE_TOOLS.contains(&t), "{t}");
        }
        for t in ["exeat.write", "exeat.edit", "exeat.exec"] {
            assert!(FILE_WRITE_TOOLS.contains(&t), "{t}");
        }
    }

    #[tokio::test]
    async fn bosun_review_notify_calls_are_not_writes_and_stop_reports_writes() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(crate::paths::Paths::under(dir.path())).unwrap();
        let cfg: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/qwen3\n  aliases:\n    local/qwen3: { base_url: \"http://127.0.0.1:11434/v1\", model: qwen3 }\n",
        )
        .unwrap();
        let mut tb = Toolbox::named(&[("user__notify", crate::tools::USER_NOTIFY)]);
        let cancel = CancellationToken::new();
        let server = McpBridgeServer::start(
            Arc::clone(&engine),
            "conv_01ABCD".to_string(),
            "run_01ABCE".to_string(),
            &mut tb,
            None,
            Some(cfg),
            cancel.clone(),
        )
        .unwrap();
        let stream = UnixStream::connect(server.socket_path()).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "user__notify", "arguments": { "message": "hello" } }
        });
        write_half
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        write_half.flush().await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("response")
            .unwrap();
        // user.notify declares no readOnlyHint, but it writes no files.
        let (_, calls, writes) = server.stop().await;
        assert_eq!(calls, 1);
        assert_eq!(writes, 0);
    }

    #[tokio::test]
    async fn queued_second_tools_call_does_not_execute_after_runtime_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(crate::paths::Paths::under(dir.path())).unwrap();
        let mut sub = engine.subscribe();
        let cfg: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels:\n  default: local/qwen3\n  aliases:\n    local/qwen3: { base_url: \"http://127.0.0.1:11434/v1\", model: qwen3 }\n",
        )
        .unwrap();
        let mut tb = Toolbox::named(&[
            ("user__ask", crate::tools::USER_ASK),
            ("user__notify", crate::tools::USER_NOTIFY),
        ]);
        let cancel = CancellationToken::new();
        let server = McpBridgeServer::start(
            Arc::clone(&engine),
            "conv_01ABCD".to_string(),
            "run_01ABCD".to_string(),
            &mut tb,
            None,
            Some(cfg),
            cancel.clone(),
        )
        .unwrap();
        assert_eq!(
            server.socket_path().file_name(),
            Some(OsStr::new(SOCKET_FILENAME))
        );
        assert!(server.socket_path().as_os_str().len() <= MAX_UNIX_SOCKET_LEN);

        let stream = UnixStream::connect(server.socket_path()).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();

        // First call blocks in `user.ask` while holding `rt.state` mutex.
        let req1 = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "user__ask",
                "arguments": { "question": "wait until cancelled?" }
            }
        });
        write_half
            .write_all(format!("{req1}\n").as_bytes())
            .await
            .unwrap();
        write_half.flush().await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ev = sub.recv().await.unwrap();
                if ev.json["type"] == "approval" {
                    break;
                }
            }
        })
        .await
        .expect("first tools/call should emit pending approval");

        // Second call queues behind `rt.state.lock()`.
        let req2 = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "user__notify",
                "arguments": { "message": "must not execute" }
            }
        });
        write_half
            .write_all(format!("{req2}\n").as_bytes())
            .await
            .unwrap();
        write_half.flush().await.unwrap();

        // Let the connection loop spawn the second request task and park on `rt.state.lock()`.
        tokio::time::sleep(Duration::from_millis(50)).await;

        cancel.cancel();

        let mut responses = std::collections::HashMap::new();
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("timed out waiting for JSON-RPC response")
                .unwrap()
                .expect("unexpected EOF on bridge socket");
            let v: Value = serde_json::from_str(&line).unwrap();
            let id = v["id"].as_i64().unwrap();
            responses.insert(id, v);
        }

        let r1 = responses.get(&1).expect("response 1");
        assert_eq!(r1["result"]["isError"], json!(true));

        let r2 = responses.get(&2).expect("response 2");
        assert_eq!(r2["result"]["isError"], json!(true));
        let r2_text = r2["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        assert!(r2_text.contains("cancelled"), "{r2:?}");

        let (recovered_tb, tool_calls, _) = server.stop().await;
        recovered_tb.stop().await;
        assert_eq!(
            tool_calls, 1,
            "queued second call must not increment tool_calls"
        );

        let trace = crate::engine::read_trace(&engine.paths, "conv_01ABCD");
        let executed_tools: Vec<&str> = trace
            .iter()
            .filter(|e| e["type"] == "tool.call")
            .filter_map(|e| e["tool"].as_str())
            .collect();
        assert_eq!(executed_tools, vec!["user.ask"]);
        assert!(
            !trace.iter().any(|e| e["type"] == "notify"),
            "second call must not execute: {trace:?}"
        );
    }

    #[test]
    fn resolve_bridge_binary_from_rejects_relative_and_non_executable() {
        assert!(resolve_bridge_binary_from(Some(OsStr::new("relative/planloopd"))).is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-exec");
        std::fs::write(&file, b"hi").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_bridge_binary_from(Some(file.as_os_str())).is_err());

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_bridge_binary_from(Some(file.as_os_str())).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&file).unwrap());
    }
}
