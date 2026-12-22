//! M3: a small client for exeat's socket API (`docs/API.md` in the exeat repo).
//!
//! planloopd only ever connects to the socket (`$EXEAT_SOCKET`, else `~/.exeat/exeat.sock`).
//! It never opens, reads or lists anything else under `~/.exeat`, never reads a session's
//! `log_path`, and never approves anything: approvals are forwarded to the person.
//!
//! The record types are small local copies (no dependency on exeat-core): every field is
//! optional and unknown fields are ignored, so exeat can add fields (such as `sandbox` on
//! approvals) without breaking planloopd.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// A signed-in coding agent CLI discovered from exeat (`GET /v1/setup` and/or `GET /v1/addons`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionAgentInfo {
    pub id: String,
    pub name: String,
    pub provider_name: String,
    pub auth: String,
    pub description: String,
    /// Models this CLI can run, when exeat's `/v1/setup` or `/v1/addons` lists them
    /// (`models: [...]`). Empty when exeat doesn't say; planloop then uses its curated list.
    pub models: Vec<SubscriptionModelInfo>,
    /// How planloopd invokes this subscription agent (`"exeat-agent"` or `"host-cli"`).
    pub via: &'static str,
}

/// One model a subscription CLI can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionModelInfo {
    pub id: String,
    pub name: Option<String>,
    /// The CLI's own default model, when exeat says so.
    pub default: bool,
}

/// exeat's cap for `tail_bytes`.
pub const MAX_LOG_TAIL: usize = 4 * 1024 * 1024;

/// The socket path: `$EXEAT_SOCKET`, else `~/.exeat/exeat.sock`.
pub fn socket_path() -> Option<PathBuf> {
    std::env::var_os("EXEAT_SOCKET")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".exeat/exeat.sock")))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Approval {
    pub id: String,
    pub session_id: Option<String>,
    /// Not shipped yet (exeat's additive PR). When present it links the approval to a run.
    pub sandbox: Option<String>,
    pub label: Option<String>,
    pub detail: Option<String>,
    pub created: Option<String>,
    pub state: String,
    pub host: Option<String>,
    /// The site an "open this site?" ask is about (`linkedin.com`).
    pub site: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    pub id: String,
    pub status: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub exit_code: Option<i64>,
    pub last_line: Option<String>,
    pub stop_requested: Option<bool>,
}

#[derive(Clone)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    /// `x-exeat-truncated: true` on the log route: only the tail was sent.
    pub truncated: bool,
    pub body: Vec<u8>,
}

/// Remove ANSI escape sequences (CSI, OSC and two-byte escapes) and other control
/// characters except newline and tab. exeat's log route keeps them; the model gets plain text.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => match it.peek() {
                Some('[') => {
                    it.next();
                    // CSI: parameters and intermediates, then one final byte in @..~
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    // OSC: until BEL or ESC \\
                    while let Some(d) = it.next() {
                        if d == '\u{7}' {
                            break;
                        }
                        if d == '\u{1b}' && it.peek() == Some(&'\\') {
                            it.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    // nF escapes such as ESC ( B: intermediates 0x20-0x2F, then one final byte
                    while it.peek().is_some_and(|d| (' '..='/').contains(d)) {
                        it.next();
                    }
                    it.next();
                }
                None => {}
            },
            '\u{9b}' => {
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            '\r' => {
                // keep what a terminal would show: text after the last carriage return on a line
                if it.peek() != Some(&'\n') {
                    if let Some(nl) = out.rfind('\n') {
                        out.truncate(nl + 1);
                    } else {
                        out.clear();
                    }
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Response {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// exeat's `{"error":"..."}`, or the status.
    pub fn error(&self) -> String {
        self.json()["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("exeat answered {}", self.status))
    }
}

/// A streamed response body from the exeat socket.
pub struct Stream {
    pub status: u16,
    pub content_type: String,
    pub retry_after: Option<String>,
    chunked: bool,
    s: UnixStream,
    raw: Vec<u8>,
    done: bool,
}

impl Stream {
    /// The next piece of the body, `None` at the end.
    pub async fn next(&mut self) -> Option<Result<Vec<u8>, String>> {
        self.next_bounded(usize::MAX).await
    }

    pub(crate) async fn next_bounded(&mut self, limit: usize) -> Option<Result<Vec<u8>, String>> {
        loop {
            if self.raw.len() > limit {
                return Some(Err("response too large".into()));
            }
            if self.done {
                return None;
            }
            if self.chunked {
                let mut out = Vec::new();
                match dechunk(&mut self.raw, &mut out) {
                    Ok(true) => self.done = true,
                    Ok(false) => {}
                    Err(e) => return Some(Err(e)),
                }
                if !out.is_empty() {
                    return Some(Ok(out));
                }
                if self.done {
                    return None;
                }
            } else if !self.raw.is_empty() {
                return Some(Ok(std::mem::take(&mut self.raw)));
            }
            let mut chunk = [0u8; 8192];
            match self.s.read(&mut chunk).await {
                Ok(0) => {
                    self.done = true;
                    return None;
                }
                Ok(n) => self.raw.extend_from_slice(&chunk[..n]),
                Err(e) => return Some(Err(e.to_string())),
            }
        }
    }

    /// The whole remaining body.
    pub async fn text(mut self) -> String {
        let mut all = Vec::new();
        while let Some(Ok(b)) = self.next().await {
            all.extend_from_slice(&b);
        }
        String::from_utf8_lossy(&all).into_owned()
    }
}

/// Capabilities exeat advertises for one turn (#101).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExeatCapabilities {
    /// exeat can mount `mcp_bridge_socket` into the container.
    pub mcp_bridge: bool,
    /// exeat understands `"auth": "subscription"` on `POST /v1/sessions`.
    pub subscription_auth: bool,
}

/// Recent `GET /v1/setup` responses, keyed by exeat socket. Resolving a message's model
/// reads `/v1/setup` just before the turn starts; the turn's capability probe reuses that
/// response (once, within [`SETUP_REUSE_WINDOW`]) so each turn reads `/v1/setup` once
/// (Bosun review on PR #102).
type RecentSetup = Vec<(PathBuf, Instant, Result<Response, String>)>;
static RECENT_SETUP: std::sync::Mutex<RecentSetup> = std::sync::Mutex::new(Vec::new());
const SETUP_REUSE_WINDOW: Duration = Duration::from_secs(2);

fn recent_setup_lock() -> std::sync::MutexGuard<'static, RecentSetup> {
    RECENT_SETUP.lock().unwrap_or_else(|e| e.into_inner())
}

impl Client {
    /// `GET /v1/setup`, remembering the outcome for the turn's capability probe.
    async fn setup_within(&self, limit: Duration) -> Result<Response, String> {
        let res = self.request_within("GET", "/v1/setup", None, limit).await;
        let mut cache = recent_setup_lock();
        cache.retain(|(sock, at, _)| *sock != self.socket && at.elapsed() < SETUP_REUSE_WINDOW);
        cache.push((self.socket.clone(), Instant::now(), res.clone()));
        res
    }

    /// `/v1/setup` for the capability probe: the response model resolution just read, if it
    /// is recent, otherwise a fresh request.
    async fn take_setup_for_probe(&self, limit: Duration) -> Result<Response, String> {
        {
            let mut cache = recent_setup_lock();
            if let Some(i) = cache
                .iter()
                .position(|(sock, at, _)| *sock == self.socket && at.elapsed() < SETUP_REUSE_WINDOW)
            {
                return cache.remove(i).2;
            }
        }
        self.request_within("GET", "/v1/setup", None, limit).await
    }
}

pub struct Client {
    pub socket: PathBuf,
}

/// Decode as many complete chunks of an HTTP/1.1 chunked body as `raw` holds, moving their
/// data into `out`. Returns true at the terminating zero-size chunk.
fn dechunk(raw: &mut Vec<u8>, out: &mut Vec<u8>) -> Result<bool, String> {
    loop {
        let Some(eol) = raw.windows(2).position(|w| w == b"\r\n") else {
            return Ok(false);
        };
        let line = String::from_utf8_lossy(&raw[..eol]).to_string();
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)
            .map_err(|_| format!("bad chunk size {line:?}"))?;
        if size == 0 {
            raw.clear();
            return Ok(true);
        }
        // The size comes off the wire: a huge one must not overflow the arithmetic.
        let data_at = eol + 2;
        let data_end = data_at
            .checked_add(size)
            .ok_or_else(|| format!("bad chunk size {line:?}"))?;
        let next = data_end
            .checked_add(2)
            .ok_or_else(|| format!("bad chunk size {line:?}"))?;
        if raw.len() < next {
            return Ok(false);
        }
        out.extend_from_slice(&raw[data_at..data_end]);
        raw.drain(..next);
    }
}

struct Head {
    status: u16,
    chunked: bool,
    truncated: bool,
    content_type: String,
}

/// Split off the response head once `buf` holds all of it.
fn parse_head(buf: &mut Vec<u8>) -> Result<Option<Head>, String> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&buf[..end]).to_string();
    buf.drain(..end + 4);
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("bad response from exeat")?;
    let mut head = Head {
        status,
        chunked: false,
        truncated: false,
        content_type: String::new(),
    };
    for l in lines {
        let lower = l.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("transfer-encoding:") {
            head.chunked = v.contains("chunked");
        } else if let Some(v) = lower.strip_prefix("x-exeat-truncated:") {
            head.truncated = v.trim() == "true";
        } else if let Some(v) = lower.strip_prefix("content-type:") {
            head.content_type = v.trim().to_string();
        }
    }
    Ok(Some(head))
}

/// The name planloopd gives exeat on every egress call (`x-exeat-client`).
pub const CLIENT: &str = "planloopd";

impl Client {
    pub fn from_env() -> Option<Self> {
        socket_path().map(|socket| Self { socket })
    }

    async fn connect(&self) -> Result<UnixStream, String> {
        UnixStream::connect(&self.socket).await.map_err(|e| {
            format!(
                "exeat is not reachable at {} ({e}); start the exeat app or `exeat daemon`",
                self.socket.display()
            )
        })
    }

    async fn send_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        accept: &str,
    ) -> Result<UnixStream, String> {
        let mut s = self.connect().await?;
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: exeat\r\nConnection: close\r\nAccept: {accept}\r\n"
        );
        if body.is_some() || method == "POST" {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(&payload);
        s.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("exeat: {e}"))?;
        Ok(s)
    }

    /// One request, `Connection: close`, whole body.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Response, String> {
        self.request_within(method, path, body, REQUEST_TIMEOUT)
            .await
    }

    /// [`Self::request`] with its own time limit, for a call that takes a while (a clone).
    pub async fn request_within(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        limit: Duration,
    ) -> Result<Response, String> {
        let fut = async {
            let mut s = self
                .send_request(method, path, body, "application/json")
                .await?;
            let mut buf = Vec::new();
            s.read_to_end(&mut buf)
                .await
                .map_err(|e| format!("exeat: {e}"))?;
            let head = parse_head(&mut buf)?.ok_or("exeat closed the connection early")?;
            let body = if head.chunked {
                let mut out = Vec::new();
                dechunk(&mut buf, &mut out)?;
                out
            } else {
                buf
            };
            Ok(Response {
                status: head.status,
                content_type: head.content_type,
                truncated: head.truncated,
                body,
            })
        };
        tokio::time::timeout(limit, fut)
            .await
            .map_err(|_| format!("exeat gave no answer to {method} {path}"))?
    }

    /// Subscribe to `GET /v1/events`. Each `data:` line arrives as one JSON value. The
    /// receiver closes when exeat closes the stream; dropping it ends the subscription.
    pub async fn events(&self) -> Result<mpsc::Receiver<Value>, String> {
        let mut s = self
            .send_request("GET", "/v1/events", None, "text/event-stream")
            .await?;
        let mut raw = Vec::new();
        let head = loop {
            let mut chunk = [0u8; 4096];
            let n = tokio::time::timeout(REQUEST_TIMEOUT, s.read(&mut chunk))
                .await
                .map_err(|_| "exeat events: no answer".to_string())?
                .map_err(|e| format!("exeat events: {e}"))?;
            if n == 0 {
                return Err("exeat closed the event stream".into());
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(h) = parse_head(&mut raw)? {
                break h;
            }
        };
        if head.status != 200 {
            return Err(format!("exeat events answered {}", head.status));
        }
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut text: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                if head.chunked {
                    let done = match dechunk(&mut raw, &mut text) {
                        Ok(d) => d,
                        Err(_) => return,
                    };
                    if done {
                        return;
                    }
                } else {
                    text.append(&mut raw);
                }
                while let Some(i) = text.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = text.drain(..=i).collect();
                    let line = String::from_utf8_lossy(&line);
                    let Some(data) = line.trim_end().strip_prefix("data:") else {
                        continue;
                    };
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        if tx.send(v).await.is_err() {
                            return;
                        }
                    }
                }
                let n = tokio::select! {
                    _ = tx.closed() => return,
                    r = s.read(&mut chunk) => match r { Ok(0) | Err(_) => return, Ok(n) => n },
                };
                raw.extend_from_slice(&chunk[..n]);
            }
        });
        Ok(rx)
    }

    /// Signed-in subscription coding agents (`claude`, `codex`, `grok`, `agy`) currently
    /// usable through exeat. Checks `GET /v1/setup` (active policy + auth status) and
    /// supplements/falls back with `GET /v1/addons` when available.
    pub async fn subscription_agents(&self) -> Vec<SubscriptionAgentInfo> {
        self.subscription_agents_with_agy_policy().await.0
    }

    /// Returns signed-in subscription agents from exeat plus whether host `agy` fallback
    /// must be blocked:
    /// - `true` only when exeat's policy cannot be read (so it is unknown whether exeat
    ///   sandboxes `agy`): `/v1/setup` returned non-2xx, returned 200 without a parseable
    ///   `agents` array, or failed/timed out while exeat is present/reachable.
    /// - `false` when `/v1/setup` was read, regardless of whether it lists `agy` with
    ///   `available: false` (exeat always lists `agy`; `available: false` only means the
    ///   loaded exeat policy does not define an `agy` agent) or omits it. In that case the
    ///   unmodified host `agy` CLI is used unless `PLANLOOP_AGY_BIN=none` disables it.
    ///   An explicit denial flag on the `agy` row (`denied`/`disabled`/`blocked`: true),
    ///   should a future exeat add one, also blocks the fallback.
    pub async fn subscription_agents_with_agy_policy(&self) -> (Vec<SubscriptionAgentInfo>, bool) {
        self.subscription_agents_with_agy_policy_inner(true).await
    }

    /// Same as [`Self::subscription_agents_with_agy_policy`], without populating `RECENT_SETUP`
    /// so background cache warmup never consumes a subsequent turn's capability probe.
    pub async fn subscription_agents_with_agy_policy_uncached(
        &self,
    ) -> (Vec<SubscriptionAgentInfo>, bool) {
        self.subscription_agents_with_agy_policy_inner(false).await
    }

    /// As above, plus whether exeat answered at least one of the two requests (a probe that
    /// got no answer is a failure and is not cached).
    pub async fn subscription_agents_probe_uncached(
        &self,
    ) -> (Vec<SubscriptionAgentInfo>, bool, bool) {
        let (setup_res, addons_res) = tokio::join!(
            self.request_within("GET", "/v1/setup", None, Duration::from_secs(2)),
            self.request_within("GET", "/v1/addons", None, Duration::from_secs(2)),
        );
        let answered = setup_res.is_ok() || addons_res.is_ok();
        let setup_ok = setup_res.as_ref().ok().filter(|r| r.ok()).map(|r| r.json());
        let addons_ok = addons_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .map(|r| r.json());
        let agents = parse_subscription_agents(setup_ok.as_ref(), addons_ok.as_ref());
        let socket_exists = self.socket.exists();
        let agy_disabled_by_setup = match &setup_res {
            Ok(r) if r.ok() => match setup_ok.as_ref().and_then(|s| s["agents"].as_array()) {
                None => true,
                Some(arr) => arr
                    .iter()
                    .find(|r| r["name"].as_str() == Some("agy"))
                    .is_some_and(agy_row_explicitly_denied),
            },
            Ok(_) => true,
            Err(_) => socket_exists || addons_res.is_ok(),
        };
        (agents, agy_disabled_by_setup, answered)
    }

    async fn subscription_agents_with_agy_policy_inner(
        &self,
        cache_setup_for_probe: bool,
    ) -> (Vec<SubscriptionAgentInfo>, bool) {
        let socket_exists = self.socket.exists();
        let setup_fut = async {
            if cache_setup_for_probe {
                self.setup_within(Duration::from_secs(2)).await
            } else {
                self.request_within("GET", "/v1/setup", None, Duration::from_secs(2))
                    .await
            }
        };
        let (setup_res, addons_res) = tokio::join!(
            setup_fut,
            self.request_within("GET", "/v1/addons", None, Duration::from_secs(2)),
        );
        let setup_ok = setup_res.as_ref().ok().filter(|r| r.ok()).map(|r| r.json());
        let addons_ok = addons_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .map(|r| r.json());
        let agents = parse_subscription_agents(setup_ok.as_ref(), addons_ok.as_ref());
        let agy_disabled_by_setup = match &setup_res {
            Ok(r) if r.ok() => match setup_ok.as_ref().and_then(|s| s["agents"].as_array()) {
                // 200 OK without a parseable "agents" array (malformed JSON or unexpected
                // shape): cannot confirm agy policy, so fail closed.
                None => true,
                Some(arr) => arr
                    .iter()
                    .find(|r| r["name"].as_str() == Some("agy"))
                    .is_some_and(agy_row_explicitly_denied),
            },
            // Exeat answered with a non-2xx status on /v1/setup: fail closed.
            Ok(_) => true,
            // /v1/setup errored or timed out: fail closed whenever exeat is present/reachable.
            Err(_) => socket_exists || addons_res.is_ok(),
        };
        (agents, agy_disabled_by_setup)
    }

    /// E1 discovery: the providers exeat's egress serves. `GET /v1/health` must list the
    /// `egress.v1` capability and the provider under `egress.providers`; anything else
    /// (older exeat, no egress, not running) is an empty list. /v1/models is never probed.
    pub async fn egress_providers(&self) -> Vec<String> {
        let Ok(r) = self.request("GET", "/v1/health", None).await else {
            return vec![];
        };
        if !r.ok() {
            return vec![];
        }
        let h = r.json();
        let cap = h["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "egress.v1"));
        if !cap {
            return vec![];
        }
        h["egress"]["providers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Probe exeat's capabilities once per turn: `GET /v1/health` and `GET /v1/setup`, each
    /// read exactly once (#101, Bosun review on PR #102).
    ///
    /// A transport error, timeout, or non-2xx status on either endpoint is an `Err`, so the
    /// turn fails cleanly instead of silently falling back to legacy/API-key mode. A valid
    /// 200 response from an older exeat that lacks `mcp_bridge` / `subscription_signed_in`
    /// is `Ok` with both flags `false`.
    pub async fn probe_capabilities(&self, agent: &str) -> Result<ExeatCapabilities, String> {
        let (health, setup) = tokio::join!(
            self.request_within("GET", "/v1/health", None, Duration::from_secs(2)),
            self.take_setup_for_probe(Duration::from_secs(2)),
        );
        let health = match health {
            Ok(r) if r.ok() => r.json(),
            Ok(r) => {
                return Err(format!(
                    "exeat capability probe failed: GET /v1/health returned HTTP {}",
                    r.status
                ))
            }
            Err(e) => {
                return Err(format!(
                    "exeat capability probe failed: GET /v1/health: {e}"
                ))
            }
        };
        let setup = match setup {
            Ok(r) if r.ok() => r.json(),
            Ok(r) => {
                return Err(format!(
                    "exeat capability probe failed: GET /v1/setup returned HTTP {}",
                    r.status
                ))
            }
            Err(e) => return Err(format!("exeat capability probe failed: GET /v1/setup: {e}")),
        };
        let health_bridge = health["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "mcp_bridge" || x == "mcp_bridge.v1"));
        let setup_bridge = setup["mcp_bridge"].as_bool() == Some(true);
        let row_subscription = setup["agents"].as_array().is_some_and(|arr| {
            arr.iter().any(|row| {
                row["name"].as_str() == Some(agent) && row["subscription_signed_in"].is_boolean()
            })
        });
        Ok(ExeatCapabilities {
            mcp_bridge: health_bridge || setup_bridge,
            subscription_auth: health_bridge || setup_bridge || row_subscription,
        })
    }

    /// A request whose body is read as it arrives (SSE from the egress). `headers` are extra
    /// request headers. The head is returned once it is in; `Stream::next` yields body bytes.
    pub async fn stream(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &Value,
    ) -> Result<Stream, String> {
        let mut s = self.connect().await?;
        let payload = if method == "GET" {
            String::new()
        } else {
            body.to_string()
        };
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: exeat\r\nConnection: close\r\nAccept: text/event-stream, application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(&payload);
        s.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("exeat: {e}"))?;
        let mut raw = Vec::new();
        let mut head_lines = String::new();
        let head = loop {
            let mut chunk = [0u8; 8192];
            let n = s
                .read(&mut chunk)
                .await
                .map_err(|e| format!("exeat: {e}"))?;
            if n == 0 {
                return Err("exeat closed the connection before answering".into());
            }
            raw.extend_from_slice(&chunk[..n]);
            if raw.len() > 65536 {
                return Err("response headers too large".into());
            }
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                head_lines = String::from_utf8_lossy(&raw[..end]).to_string();
            }
            if let Some(h) = parse_head(&mut raw)? {
                break h;
            }
        };
        let retry_after = head_lines.split("\r\n").find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("retry-after:")
                .map(|v| v.trim().to_string())
        });
        Ok(Stream {
            status: head.status,
            content_type: head.content_type,
            retry_after,
            chunked: head.chunked,
            s,
            raw,
            done: false,
        })
    }

    pub async fn sessions(&self) -> Result<Vec<SessionRecord>, String> {
        let r = self.request("GET", "/v1/sessions", None).await?;
        if !r.ok() {
            return Err(r.error());
        }
        Ok(serde_json::from_value(r.json()["sessions"].clone()).unwrap_or_default())
    }

    /// `GET /v1/sessions/{id}/log?tail_bytes=N` (exeat PR #2): text/plain, keys already shown
    /// as `[redacted]`, ANSI codes kept. Always asks for a tail (exeat caps it at 4 MiB and
    /// answers 413 to an untailed request for a bigger log). Returns the text with ANSI codes
    /// stripped and whether exeat cut it (`x-exeat-truncated: true`), or `None` when the route
    /// is not there (404) or fails; the caller then falls back to `last_line`. The text is
    /// untrusted sandbox output.
    pub async fn log_tail(&self, id: &str, tail_bytes: usize) -> Option<(String, bool)> {
        let tail = tail_bytes.clamp(1, MAX_LOG_TAIL);
        let r = self
            .request(
                "GET",
                &format!("/v1/sessions/{id}/log?tail_bytes={tail}"),
                None,
            )
            .await
            .ok()?;
        if r.status != 200 || !r.content_type.starts_with("text/plain") {
            return None;
        }
        Some((strip_ansi(&String::from_utf8_lossy(&r.body)), r.truncated))
    }

    pub async fn stop(&self, id: &str) -> Result<(), String> {
        let r = self
            .request("POST", &format!("/v1/sessions/{id}/stop"), None)
            .await?;
        if r.ok() || r.status == 409 {
            Ok(())
        } else {
            Err(r.error())
        }
    }
}

/// Models listed on an exeat agent row, if it has a non-empty `models` array. Entries may be
/// plain ids (`"gpt-6.2-astra"`) or objects (`{"id": ..., "name": ..., "default": true}`;
/// `model` is accepted in place of `id`).
fn parse_agent_models(row: Option<&Value>) -> Option<Vec<SubscriptionModelInfo>> {
    let arr = row?.get("models")?.as_array()?;
    let mut out: Vec<SubscriptionModelInfo> = Vec::new();
    for m in arr {
        let (id, name, default) = if let Some(id) = m.as_str() {
            (id, None, false)
        } else {
            let Some(id) = m["id"].as_str().or_else(|| m["model"].as_str()) else {
                continue;
            };
            (
                id,
                m["name"].as_str().filter(|n| !n.trim().is_empty()),
                m["default"].as_bool() == Some(true),
            )
        };
        let id = id.trim();
        if !crate::config::valid_subscription_model_id(id) || out.iter().any(|x| x.id == id) {
            continue;
        }
        out.push(SubscriptionModelInfo {
            id: id.to_string(),
            name: name.map(str::to_string),
            default,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// Pure parser for signed-in subscription coding agents from exeat's `/v1/setup` and `/v1/addons`.
/// True when an exeat `/v1/setup` agent row carries an explicit denial flag. exeat itself
/// has no such field today; `available: false` is NOT a denial (it means "not defined in
/// the loaded policy").
fn agy_row_explicitly_denied(row: &Value) -> bool {
    ["denied", "disabled", "blocked"]
        .iter()
        .any(|k| row[*k].as_bool() == Some(true))
}

pub fn parse_subscription_agents(
    setup: Option<&Value>,
    addons: Option<&Value>,
) -> Vec<SubscriptionAgentInfo> {
    let setup_agents = setup.and_then(|s| s["agents"].as_array());
    let addon_agents = addons.and_then(|a| a["agents"].as_array());
    let mut out = Vec::new();
    for &id in crate::config::SUBSCRIPTION_AGENTS {
        let s_row =
            setup_agents.and_then(|arr| arr.iter().find(|r| r["name"].as_str() == Some(id)));
        let a_row =
            addon_agents.and_then(|arr| arr.iter().find(|r| r["name"].as_str() == Some(id)));

        let (usable, auth) = if let Some(s) = s_row {
            let avail = s["available"].as_bool() == Some(true);
            let auth_str = s["auth"].as_str().unwrap_or("").trim();
            // Containerized subscription profiles (exeat#45) report readiness with
            // `subscription_signed_in`. When present it decides sign-in; a signed-in
            // subscription agent is usable even if the loaded policy's `available` flag
            // only describes API-key agents.
            match s["subscription_signed_in"].as_bool() {
                Some(sub) => (sub, "subscription".to_string()),
                None => {
                    let signed_in = !auth_str.is_empty() && auth_str != "none";
                    (avail && signed_in, auth_str.to_string())
                }
            }
        } else if let Some(a) = a_row {
            let installed = a["installed"].as_bool() == Some(true);
            let signed_in = a["signed_in"].as_bool() == Some(true);
            let auth_str = a["auth"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("subscription");
            (installed && signed_in, auth_str.to_string())
        } else {
            (false, String::new())
        };

        if !usable {
            continue;
        }
        let name = a_row
            .and_then(|r| r["title"].as_str())
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| crate::tools::agent_display_name(id));
        let description = s_row
            .and_then(|r| r["description"].as_str())
            .filter(|d| !d.trim().is_empty())
            .or_else(|| a_row.and_then(|r| r["description"].as_str()))
            .unwrap_or("")
            .to_string();
        let models = parse_agent_models(s_row)
            .unwrap_or_else(|| parse_agent_models(a_row).unwrap_or_default());
        out.push(SubscriptionAgentInfo {
            id: id.to_string(),
            name,
            provider_name: crate::config::subscription_provider_label(id).to_string(),
            auth,
            description,
            models,
            via: "exeat-agent",
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_keeps_text() {
        assert_eq!(
            strip_ansi("\u{1b}[1;32mok\u{1b}[0m 3 tests\n"),
            "ok 3 tests\n"
        );
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}hi\u{1b}(B!"), "hi!");
        assert_eq!(strip_ansi("10%\r50%\r100%\ndone\r\n"), "100%\ndone\n");
        assert_eq!(strip_ansi("a\u{0}b\tc"), "ab\tc");
    }

    #[test]
    fn dechunks_across_reads() {
        let mut raw = b"5\r\nhello\r\n3\r\nabc".to_vec();
        let mut out = Vec::new();
        assert!(!dechunk(&mut raw, &mut out).unwrap());
        assert_eq!(out, b"hello");
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        assert!(dechunk(&mut raw, &mut out).unwrap());
        assert_eq!(out, b"helloabc");
    }

    #[test]
    fn approval_ignores_unknown_fields_and_reads_sandbox() {
        let a: Approval = serde_json::from_str(
            r#"{"id":"ap_1","state":"pending","sandbox":"sbx_ab12","push":{"x":1},"new":true}"#,
        )
        .unwrap();
        assert_eq!(a.sandbox.as_deref(), Some("sbx_ab12"));
        let a: Approval =
            serde_json::from_str(r#"{"id":"ap_1","session_id":"ses_1","state":"approved"}"#)
                .unwrap();
        assert!(a.sandbox.is_none());
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn a_huge_chunk_size_is_an_error_not_an_overflow() {
        for line in ["ffffffffffffffff", "fffffffffffffffe", "fffffffffffffffd"] {
            let mut raw = format!("{line}\r\nabc\r\n").into_bytes();
            let mut out = Vec::new();
            assert!(dechunk(&mut raw, &mut out).is_err(), "{line}");
            assert!(out.is_empty());
        }
        // Big but not overflowing: wait for more data, no panic.
        let mut raw = b"7fffffffffffffff\r\nabc".to_vec();
        assert_eq!(dechunk(&mut raw, &mut Vec::new()), Ok(false));
        // Garbage sizes.
        for line in ["zz", "", "-1", "0x10", "é"] {
            let mut raw = format!("{line}\r\nabc\r\n").into_bytes();
            assert!(dechunk(&mut raw, &mut Vec::new()).is_err(), "{line:?}");
        }
    }

    #[test]
    fn random_bytes_never_panic_dechunk() {
        let pieces: &[&[u8]] = &[
            b"\r\n",
            b"0",
            b"5",
            b"ffffffffffffffff",
            b"7fffffffffffffff",
            b";ext",
            b"abc",
            "é".as_bytes(),
            &[0xff, 0xfe],
        ];
        let mut seed = 0x1234_5678_9abc_def1_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..5000 {
            let mut raw: Vec<u8> = Vec::new();
            for _ in 0..(next() % 8) {
                raw.extend_from_slice(pieces[(next() % pieces.len() as u64) as usize]);
            }
            let _ = dechunk(&mut raw, &mut Vec::new());
        }
    }
}

#[cfg(test)]
mod subscription_agent_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_signed_in_subscription_agents_from_setup_and_addons() {
        let setup = json!({
            "agents": [
                {"name": "claude", "available": true, "auth": "subscription", "description": "Claude Code CLI"},
                {"name": "codex", "available": true, "auth": "none"},
                {"name": "grok", "available": false, "auth": "subscription"},
                {"name": "ollama", "available": true, "auth": "local"}
            ]
        });
        let addons = json!({
            "agents": [
                {"name": "claude", "title": "Claude Code", "installed": true, "signed_in": true},
                {"name": "agy", "title": "Antigravity", "installed": true, "signed_in": true}
            ]
        });
        let got = parse_subscription_agents(Some(&setup), Some(&addons));
        let ids: Vec<&str> = got.iter().map(|a| a.id.as_str()).collect();
        // claude from setup, agy from addons fallback (not listed in setup); codex has auth=none, grok available=false, ollama excluded.
        assert_eq!(ids, vec!["claude", "agy"]);
        assert_eq!(got[0].provider_name, "Claude Code");
        assert_eq!(got[1].provider_name, "Antigravity");
    }

    #[test]
    fn parses_per_agent_models_when_exeat_lists_them() {
        let setup = json!({
            "agents": [
                {"name": "claude", "available": true, "auth": "subscription",
                 "models": ["claude-opus-5-5", {"id": "claude-sonnet-5-5", "name": "Sonnet 5.5"}, "-bad", "claude-opus-5-5"]},
                {"name": "codex", "available": true, "auth": "subscription"}
            ]
        });
        let addons = json!({
            "agents": [
                {"name": "codex", "title": "Codex", "installed": true, "signed_in": true,
                 "models": [{"model": "gpt-6.2-astra", "default": true}]}
            ]
        });
        let got = parse_subscription_agents(Some(&setup), Some(&addons));
        assert_eq!(got.len(), 2);
        let ids: Vec<&str> = got[0].models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["claude-opus-5-5", "claude-sonnet-5-5"]);
        assert_eq!(got[0].models[1].name.as_deref(), Some("Sonnet 5.5"));
        assert!(!got[1].models.is_empty());
        assert_eq!(got[1].models[0].id, "gpt-6.2-astra");
        assert!(got[1].models[0].default);
    }
}
