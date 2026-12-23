//! A minimal MCP client (JSON-RPC, protocol 2025-06-18; older servers are accepted).
//!
//! planloopd starts each `trust: host` server from `config.yaml` as a child process for the
//! length of one run (or one `/v1/tools` listing), runs `initialize` and `tools/list`, calls
//! tools, and kills the child at the end. A missing or broken server is reported, never fatal.
//! The child gets no extra environment and its stderr is discarded.
//!
//! A `trust: remote` server is a remote MCP server on the Streamable HTTP transport. exeat
//! keeps its address and token; planloopd speaks to it through exeat's socket at
//! `/v1/egress/mcp/<name>` with a fixed placeholder, so the token never reaches planloopd,
//! the model or the sandbox. See [`HttpLink`].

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

/// The placeholder planloopd sends on exeat's remote MCP egress. exeat swaps in the real token.
pub const REMOTE_PLACEHOLDER: &str = "Bearer exeat-egress-mcp-placeholder";
/// What a call to a service that wants the person to sign in comes to.
pub const SIGNED_OUT: &str = "the user is signed out of this service and has to sign in to it again in Settings \u{203a} Connections";
/// The most one remote answer may hold.
const MAX_REMOTE_BODY: usize = 16 * 1024 * 1024;

/// One running MCP server.
pub struct Session {
    pub name: String,
    pub tools: Vec<Value>,
    /// The server's `instructions` from `initialize`, if any (Musterbook sends usage rules).
    pub instructions: Option<String>,
    link: Link,
    next_id: u64,
}

// One per server per run: the size of the stdio variant does not matter.
#[allow(clippy::large_enum_variant)]
enum Link {
    Stdio {
        child: Child,
        stdin: ChildStdin,
        lines: Lines<BufReader<ChildStdout>>,
    },
    Http(HttpLink),
}

impl Session {
    /// Start the server and run `initialize` + `tools/list`.
    pub async fn start(name: &str, server: &McpServer) -> Result<Self, String> {
        let mut s = Self::open(name, server)?;
        let outcome = tokio::time::timeout(START_TIMEOUT, s.handshake())
            .await
            .map_err(|_| format!("no answer within {}s", START_TIMEOUT.as_secs()))
            .and_then(|r| r);
        if let Err(e) = outcome {
            // A remote session the server already opened is ended, not left behind. A child
            // process is killed when it is dropped.
            if let Link::Http(h) = &mut s.link {
                h.close().await;
            }
            return Err(e);
        }
        Ok(s)
    }

    fn open(name: &str, server: &McpServer) -> Result<Self, String> {
        let link = if server.is_remote() {
            let remote = server.remote.as_deref().unwrap_or(name);
            Link::Http(HttpLink::through_exeat(remote)?)
        } else {
            Self::spawn(server)?
        };
        Ok(Self {
            name: name.to_string(),
            tools: vec![],
            instructions: None,
            link,
            next_id: 0,
        })
    }

    fn spawn(server: &McpServer) -> Result<Link, String> {
        if server.command.is_empty() {
            return Err("no command to start".into());
        }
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
        Ok(Link::Stdio {
            child,
            stdin,
            lines,
        })
    }

    async fn handshake(&mut self) -> Result<(), String> {
        let s = self;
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
        if let Link::Http(h) = &mut s.link {
            // Sent on every later message. Only a date-like version goes in a header.
            h.protocol = init["protocolVersion"]
                .as_str()
                .filter(|v| v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
                .map(str::to_string);
        }
        s.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        let tools = s.request("tools/list", json!({})).await?;
        s.tools = tools["tools"].as_array().cloned().unwrap_or_default();
        Ok(())
    }

    async fn send(&mut self, v: Value) -> Result<(), String> {
        match &mut self.link {
            Link::Stdio { stdin, .. } => {
                let mut line = v.to_string();
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| format!("write: {e}"))?;
                stdin.flush().await.map_err(|e| format!("write: {e}"))
            }
            Link::Http(h) => h.post(&v, None).await.map(|_| ()),
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if let Link::Http(h) = &mut self.link {
            let v = h
                .post(&msg, Some(id))
                .await?
                .ok_or("the server sent no answer")?;
            return answer_of(&v);
        }
        self.send(msg).await?;
        let Link::Stdio { lines, .. } = &mut self.link else {
            unreachable!("http answered above")
        };
        loop {
            let line = lines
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
            return answer_of(&v);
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
        let (mut stdin, mut child) = match self.link {
            Link::Stdio { stdin, child, .. } => (stdin, child),
            Link::Http(mut h) => {
                h.close().await;
                return;
            }
        };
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

/// A JSON-RPC response's result, or its error as text.
fn answer_of(v: &Value) -> Result<Value, String> {
    if let Some(err) = v.get("error") {
        return Err(format!(
            "error: {}",
            err["message"].as_str().unwrap_or("unknown")
        ));
    }
    Ok(v["result"].clone())
}

/// The Streamable HTTP transport (MCP 2025-06-18), through exeat's remote MCP egress.
///
/// Every message is one `POST` with `Accept: application/json, text/event-stream`. A request's
/// answer comes back as one JSON message or as a stream of Server-Sent Events, read until the
/// message with the request's `id`; notifications get `202`. The `Mcp-Session-Id` the server
/// gives on `initialize` goes on every later message, with `MCP-Protocol-Version`, and a `DELETE`
/// ends the session at the end of the run. A request the server makes of us mid-stream (`ping`,
/// or anything this client does not offer) is answered with its own `POST`.
pub struct HttpLink {
    client: crate::exeat::Client,
    path: String,
    session: Option<String>,
    protocol: Option<String>,
}

impl HttpLink {
    pub fn through_exeat(remote: &str) -> Result<Self, String> {
        let valid = remote.len() <= 32
            && remote.starts_with(|c: char| c.is_ascii_lowercase())
            && remote
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid {
            return Err(format!("`{remote}` is not a remote server name"));
        }
        let client = crate::exeat::Client::from_env()
            .ok_or("remote MCP servers need exeat, and its socket was not found")?;
        Ok(Self::with_client(client, remote))
    }

    pub fn with_client(client: crate::exeat::Client, remote: &str) -> Self {
        Self {
            client,
            path: format!("/v1/egress/mcp/{remote}"),
            session: None,
            protocol: None,
        }
    }

    fn headers(&self, accept: bool) -> Vec<(&'static str, String)> {
        let mut h: Vec<(&'static str, String)> = vec![
            ("x-exeat-client", crate::exeat::CLIENT.into()),
            ("Authorization", REMOTE_PLACEHOLDER.into()),
        ];
        if accept {
            h.push(("Accept", "application/json, text/event-stream".into()));
            h.push(("Content-Type", "application/json".into()));
        }
        if let Some(id) = &self.session {
            h.push(("Mcp-Session-Id", id.clone()));
        }
        if let Some(v) = &self.protocol {
            h.push(("MCP-Protocol-Version", v.clone()));
        }
        h
    }

    /// Send one message. With `want`, wait for the response with that id and return it.
    pub async fn post(&mut self, msg: &Value, want: Option<u64>) -> Result<Option<Value>, String> {
        let body = msg.to_string();
        let mut st = self
            .client
            .stream_raw("POST", &self.path, &self.headers(true), body.as_bytes())
            .await?;
        if !(200..300).contains(&st.status) {
            let status = st.status;
            let text = read_all(&mut st, 64 * 1024).await.unwrap_or_default();
            return Err(refusal(status, &text, self.session.is_some()));
        }
        // The session id is the one a successful `initialize` hands out; later answers can't
        // change it.
        if msg["method"] == "initialize" {
            if let Some(id) = st.header("mcp-session-id") {
                if !id.is_empty()
                    && id.len() <= 512
                    && id.bytes().all(|b| (0x21..0x7f).contains(&b))
                {
                    self.session = Some(id.to_string());
                }
            }
        }
        let Some(want) = want else {
            return Ok(None);
        };
        if st.status == 202 {
            return Err("the server accepted the request but sent no answer".into());
        }
        if st.content_type.starts_with("text/event-stream") {
            return self.read_events(&mut st, want).await.map(Some);
        }
        let text = read_all(&mut st, MAX_REMOTE_BODY).await?;
        let v: Value = serde_json::from_slice(&text)
            .map_err(|_| "the server's answer is not JSON".to_string())?;
        let found = match &v {
            Value::Array(items) => items.iter().find(|m| m["id"] == json!(want)).cloned(),
            m if m["id"] == json!(want) => Some(m.clone()),
            _ => None,
        };
        found
            .map(Some)
            .ok_or_else(|| "the server's answer did not match the request".into())
    }

    async fn read_events(
        &mut self,
        st: &mut crate::exeat::Stream,
        want: u64,
    ) -> Result<Value, String> {
        let mut pending: Vec<u8> = Vec::new();
        let mut total = 0usize;
        let mut scanned = 0;
        loop {
            while let Some((event, used)) = next_event(&pending, scanned) {
                pending.drain(..used);
                scanned = 0;
                let Some(data) = event else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                for m in match v {
                    Value::Array(items) => items,
                    m => vec![m],
                } {
                    if m["id"] == json!(want)
                        && (m.get("result").is_some() || m.get("error").is_some())
                    {
                        return Ok(m);
                    }
                    if m["method"].is_string() && !m["id"].is_null() {
                        self.answer_server_request(&m).await;
                    }
                }
            }
            scanned = pending.len();
            match st.next_bounded(MAX_REMOTE_BODY).await {
                Some(Ok(chunk)) => {
                    total += chunk.len();
                    if total > MAX_REMOTE_BODY {
                        return Err("the server's answer is too large".into());
                    }
                    pending.extend_from_slice(&chunk);
                }
                Some(Err(e)) => return Err(format!("read: {e}")),
                None => return Err("the server closed the stream without an answer".into()),
            }
        }
    }

    /// The server asked us something mid-stream. `ping` gets its empty result; anything else is
    /// refused, since this client offers no capabilities (no sampling, roots or elicitation).
    async fn answer_server_request(&mut self, m: &Value) {
        let reply = if m["method"] == "ping" {
            json!({"jsonrpc":"2.0","id":m["id"].clone(),"result":{}})
        } else {
            json!({"jsonrpc":"2.0","id":m["id"].clone(),"error":{"code":-32601,"message":"not supported"}})
        };
        let headers = self.headers(true);
        let body = reply.to_string();
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            self.client
                .stream_raw("POST", &self.path, &headers, body.as_bytes()),
        )
        .await;
    }

    /// End the session, if the server gave one. Best effort: a server may answer 405.
    pub async fn close(&mut self) {
        if self.session.is_none() {
            return;
        }
        let headers = self.headers(false);
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.client.stream_raw("DELETE", &self.path, &headers, b""),
        )
        .await;
        self.session = None;
    }
}

async fn read_all(st: &mut crate::exeat::Stream, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = st.next_bounded(limit).await {
        let chunk = chunk.map_err(|e| format!("read: {e}"))?;
        if out.len() + chunk.len() > limit {
            return Err("the server's answer is too large".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// The next complete Server-Sent Event in `buf`: its joined `data` (None for an event without
/// data, like a comment or keep-alive) and how many bytes it used. `from` is how much of `buf`
/// was already searched without finding one, so a long event is not rescanned.
fn next_event(buf: &[u8], from: usize) -> Option<(Option<String>, usize)> {
    let start = from.saturating_sub(3).min(buf.len());
    let tail = &buf[start..];
    let lf = tail
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| start + i + 2);
    let crlf = tail
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| start + i + 4);
    let end = match (lf, crlf) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b)?,
    };
    let text = String::from_utf8_lossy(&buf[..end]);
    let data: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    Some(((!data.is_empty()).then(|| data.join("\n")), end))
}

/// A plain sentence for a refused or failed remote call. exeat's own refusals carry a code;
/// anything else is the server's status.
fn refusal(status: u16, body: &[u8], had_session: bool) -> String {
    let code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["code"].as_str().map(str::to_string));
    match (status, code.as_deref()) {
        (403, Some("unknown_provider")) => "this remote server is not set up on this Mac".into(),
        (403, Some("provider_not_allowed" | "client_not_allowed")) => {
            "this Mac's settings do not let the agent use remote servers".into()
        }
        (403, Some("needs_sign_in")) => SIGNED_OUT.into(),
        (403, Some(_)) => "the remote server call was refused".into(),
        (502, Some("connect_failed")) => "the remote server could not be reached".into(),
        (401, _) => "the remote server refused the credential".into(),
        (404, _) if had_session => "the remote server ended the session".into(),
        (404, _) => "the remote server's address was not found".into(),
        (429, _) => "the remote server is rate limiting; try again later".into(),
        (s, _) => format!("the remote server answered {s}"),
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
    fn sse_events_join_data_lines_and_skip_comments() {
        let buf = b": ping\n\ndata: {\"a\":\ndata: 1}\r\n\r\nrest";
        let (first, used) = next_event(buf, 0).unwrap();
        assert_eq!(first, None);
        let (second, used2) = next_event(&buf[used..], 0).unwrap();
        assert_eq!(second.as_deref(), Some("{\"a\":\n1}"));
        assert_eq!(&buf[used + used2..], b"rest");
        assert!(next_event(b"data: partial\n", 0).is_none());
        // A blank line split across reads is found from the last offset.
        assert_eq!(next_event(b"data: x\n\n", 8).map(|e| e.1), Some(9));
    }

    #[test]
    fn refusals_read_as_plain_sentences_without_details() {
        let exeat = |code: &str| format!(r#"{{"error":{{"code":"{code}","message":"x"}}}}"#);
        assert!(refusal(403, exeat("unknown_provider").as_bytes(), false).contains("not set up"));
        assert!(refusal(403, exeat("provider_not_allowed").as_bytes(), false).contains("settings"));
        assert!(refusal(502, exeat("connect_failed").as_bytes(), false).contains("reached"));
        assert_eq!(
            refusal(403, exeat("needs_sign_in").as_bytes(), true),
            SIGNED_OUT
        );
        assert!(refusal(401, b"token abc expired", false).contains("credential"));
        assert!(!refusal(401, b"token abc expired", false).contains("abc"));
        assert!(refusal(404, b"", true).contains("ended the session"));
        assert_eq!(refusal(500, b"", false), "the remote server answered 500");
    }

    #[test]
    fn remote_names_are_checked_before_any_path_is_built() {
        for bad in ["", "Shop", "../x", "a/b", "x?y", &"a".repeat(33)] {
            assert!(HttpLink::through_exeat(bad).is_err(), "{bad}");
        }
    }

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
