//! A minimal MCP client (stdio, JSON-RPC, protocol 2025-06-18; older servers are accepted).
//!
//! planloopd starts each `trust: host` server from `config.yaml` as a child process for the
//! length of one run (or one `/v1/tools` listing), runs `initialize` and `tools/list`, calls
//! tools, and kills the child at the end. A missing or broken server is reported, never fatal.
//! The child gets no extra environment and its stderr is discarded.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::config::McpServer;

pub const PROTOCOL: &str = "2025-06-18";
const START_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a server may take to exit after its stdin closes.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The longest a call that names its own `timeout_secs` may take.
const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The most time one call may also spend waiting on approvals, which does not count toward
/// its `timeout_secs`. exeat gives a command two approval windows, at most 30 minutes.
pub const APPROVAL_WAIT_CAP: Duration = Duration::from_secs(30 * 60);

/// How long an `exeat.install` may run once it is allowed: exeat runs it for up to 600 s.
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(600 + 30);

/// How long to wait for one call: `CALL_TIMEOUT`, or longer when the call names its own
/// `timeout_secs` (a command run by `exeat.exec`), with a margin for the server to answer.
pub fn call_timeout(args: &Value) -> Duration {
    args["timeout_secs"]
        .as_u64()
        .map(|s| Duration::from_secs(s.saturating_add(15)))
        .unwrap_or(CALL_TIMEOUT)
        .clamp(CALL_TIMEOUT, MAX_CALL_TIMEOUT)
}

/// One running MCP server.
pub struct Session {
    pub name: String,
    pub tools: Vec<Value>,
    /// The server's `instructions` from `initialize`, if any (Musterbook sends usage rules).
    pub instructions: Option<String>,
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Session {
    /// Start the server and run `initialize` + `tools/list`.
    pub async fn start(name: &str, server: &McpServer) -> Result<Self, String> {
        tokio::time::timeout(START_TIMEOUT, Self::start_inner(name, server))
            .await
            .map_err(|_| format!("no answer within {}s", START_TIMEOUT.as_secs()))?
    }

    async fn start_inner(name: &str, server: &McpServer) -> Result<Self, String> {
        let mut child = Command::new(&server.command)
            .args(&server.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start `{}`: {e}", server.command))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        let mut s = Self {
            name: name.to_string(),
            tools: vec![],
            instructions: None,
            child,
            stdin,
            lines,
            next_id: 0,
        };
        let init = s
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": {"name": "planloop", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if init["protocolVersion"].as_str().is_none() {
            return Err("initialize returned no protocolVersion".into());
        }
        s.instructions = init["instructions"].as_str().map(str::to_string);
        s.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        let tools = s.request("tools/list", json!({})).await?;
        s.tools = tools["tools"].as_array().cloned().unwrap_or_default();
        Ok(s)
    }

    async fn send(&mut self, v: Value) -> Result<(), String> {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write: {e}"))?;
        self.stdin.flush().await.map_err(|e| format!("write: {e}"))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .map_err(|e| format!("read: {e}"))?
                .ok_or("server closed its output")?;
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["id"] != json!(id) {
                continue; // notifications, logs, stray lines
            }
            if let Some(err) = v.get("error") {
                return Err(format!(
                    "error: {}",
                    err["message"].as_str().unwrap_or("unknown")
                ));
            }
            return Ok(v["result"].clone());
        }
    }

    /// `tools/call` with no time limit of its own: the caller keeps the clock. Used for an
    /// `exeat` call, whose clock stops while a person decides on an approval.
    pub async fn call_unbounded(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        self.request("tools/call", json!({"name": tool, "arguments": args}))
            .await
    }

    /// `tools/call`. Returns the raw MCP result (`content`, `isError`, `structuredContent?`).
    pub async fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let limit = call_timeout(&args);
        match tokio::time::timeout(
            limit,
            self.request("tools/call", json!({"name": tool, "arguments": args})),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(format!(
                "{}.{tool} gave no answer within {}s",
                self.name,
                limit.as_secs()
            )),
        }
    }

    /// The MCP stdio shutdown: close the server's stdin, give it a moment to exit on its own
    /// (`exeat mcp` stops its sandbox then), and kill it only if it is still running.
    pub async fn stop(self) {
        let Session {
            mut stdin,
            mut child,
            ..
        } = self;
        let _ = stdin.shutdown().await;
        drop(stdin);
        if tokio::time::timeout(STOP_GRACE, child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }
}

/// The text of an MCP tool result: text parts joined, else the structured content.
pub fn result_text(result: &Value) -> String {
    let parts: Vec<&str> = result["content"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|c| c["type"] == "text")
                .filter_map(|c| c["text"].as_str())
                .collect()
        })
        .unwrap_or_default();
    if !parts.is_empty() {
        return parts.join("\n");
    }
    match result.get("structuredContent") {
        Some(v) if !v.is_null() => v.to_string(),
        _ => String::new(),
    }
}

/// The structured result: `structuredContent`, else the text parsed as JSON.
pub fn result_json(result: &Value) -> Option<Value> {
    if let Some(v) = result.get("structuredContent").filter(|v| v.is_object()) {
        return Some(v.clone());
    }
    serde_json::from_str(&result_text(result)).ok()
}

/// Start, list and stop: what `GET /v1/tools` needs.
pub async fn list_tools(name: &str, server: &McpServer) -> Result<Vec<Value>, String> {
    let s = Session::start(name, server).await?;
    let tools = s.tools.clone();
    s.stop().await;
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_names_its_timeout_gets_that_long() {
        assert_eq!(call_timeout(&json!({})), CALL_TIMEOUT);
        assert_eq!(call_timeout(&json!({"timeout_secs": 5})), CALL_TIMEOUT);
        assert_eq!(
            call_timeout(&json!({"timeout_secs": 300})),
            Duration::from_secs(315)
        );
        assert_eq!(
            call_timeout(&json!({"timeout_secs": 99999})),
            MAX_CALL_TIMEOUT
        );
    }
}
