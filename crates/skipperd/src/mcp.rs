//! A minimal MCP client (stdio, JSON-RPC, protocol 2025-06-18): start a `trust: host` server
//! from `config.yaml`, initialize, list its tools, stop it. M2 uses this for discovery only
//! (`GET /v1/tools`); calling tools from the loop is M3/M4. A missing or broken server is
//! reported, never fatal.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::config::McpServer;

pub const PROTOCOL: &str = "2025-06-18";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Start the server, run `initialize` + `tools/list`, and return the `tools` array.
pub async fn list_tools(server: &McpServer) -> Result<Vec<Value>, String> {
    tokio::time::timeout(TIMEOUT, list_tools_inner(server))
        .await
        .map_err(|_| format!("no answer within {}s", TIMEOUT.as_secs()))?
}

async fn list_tools_inner(server: &McpServer) -> Result<Vec<Value>, String> {
    let mut child = Command::new(&server.command)
        .args(&server.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start `{}`: {e}", server.command))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();

    async fn send(w: &mut tokio::process::ChildStdin, v: Value) -> Result<(), String> {
        let mut s = v.to_string();
        s.push('\n');
        w.write_all(s.as_bytes()).await.map_err(|e| format!("write: {e}"))?;
        w.flush().await.map_err(|e| format!("write: {e}"))
    }
    async fn reply(
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        id: u64,
    ) -> Result<Value, String> {
        loop {
            let line = lines
                .next_line()
                .await
                .map_err(|e| format!("read: {e}"))?
                .ok_or("server closed its output")?;
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v["id"] != json!(id) {
                continue; // notifications, logs
            }
            if let Some(err) = v.get("error") {
                return Err(format!("error: {}", err["message"].as_str().unwrap_or("unknown")));
            }
            return Ok(v["result"].clone());
        }
    }

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "skipper", "version": env!("CARGO_PKG_VERSION")}
        }}),
    )
    .await?;
    let init = reply(&mut lines, 1).await?;
    if init["protocolVersion"].as_str().is_none() {
        return Err("initialize returned no protocolVersion".into());
    }
    send(&mut stdin, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await?;
    send(&mut stdin, json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})).await?;
    let tools = reply(&mut lines, 2).await?;
    drop(stdin);
    let _ = child.kill().await;
    Ok(tools["tools"].as_array().cloned().unwrap_or_default())
}
