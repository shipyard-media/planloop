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

/// What one look at exeat says about the subscription agents.
#[derive(Debug, Clone, Default)]
pub struct SubscriptionProbe {
    pub agents: Vec<SubscriptionAgentInfo>,
    /// The agents a person may use that aren't ready, and why.
    pub gaps: Vec<(String, SubscriptionGap)>,
    pub outdated: Vec<OutdatedAgent>,
    pub agy_disabled_by_setup: bool,
    pub answered: bool,
    /// Every plan a person may use, and what stands between them and it (`plans`).
    pub plans: Vec<PlanRow>,
}

/// One plan in exeat's answers, for the person who asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow {
    pub id: String,
    pub signed_in: bool,
    /// Its tool is on this Mac. `None` when nobody could say in time.
    pub installed: Option<bool>,
    pub building: bool,
    pub can_sign_in: bool,
}

/// An agent whose image was built from an older recipe than this exeat ships. It still
/// answers, but parts it needs, such as the relay to Kip's tools, may be missing (exeat#67).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutdatedAgent {
    pub id: String,
    /// Its image is being rebuilt right now.
    pub building: bool,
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
/// The stand-in bearer token planloopd sends to exeat's GitHub egress.
pub const GITHUB_EGRESS_PLACEHOLDER: &str = "exeat-egress-github-placeholder";
/// Maximum response body size read from exeat's GitHub egress (8 MiB).
pub const MAX_GITHUB_EGRESS_BODY: usize = 8 * 1024 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
const GITHUB_EGRESS_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_HEAD_BYTES: usize = 64 * 1024;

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
    pub link: Option<String>,
    pub ratelimit_remaining: Option<String>,
    pub body: Vec<u8>,
}

/// Whether exeat lets planloopd use the service `id`, from its health answer. An exeat that
/// doesn't say (before exeat#81) finds out on the call.
pub fn client_may_use(health: &Value, id: &str) -> bool {
    health["egress"]["clients"][CLIENT]
        .as_array()
        .is_none_or(|a| a.iter().any(|p| p == id))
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
    /// Response headers, names in lowercase.
    pub headers: Vec<(String, String)>,
    chunked: bool,
    s: UnixStream,
    raw: Vec<u8>,
    done: bool,
}

impl Stream {
    /// A response header by its lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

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

/// Recent `GET /v1/setup` and `GET /v1/health` responses, keyed by exeat socket.
/// Resolving a message's model reads `/v1/setup` and checking GitHub reads `/v1/health`
/// just before the turn starts; the turn's capability probe reuses each response (once,
/// within [`PROBE_REUSE_WINDOW`]) so each turn reads `/v1/health` and `/v1/setup` once
/// (Bosun review on PR #102).
type RecentResponses = Vec<(PathBuf, Instant, Result<Response, String>)>;
static RECENT_SETUP: std::sync::Mutex<RecentResponses> = std::sync::Mutex::new(Vec::new());
static RECENT_HEALTH: std::sync::Mutex<RecentResponses> = std::sync::Mutex::new(Vec::new());
const PROBE_REUSE_WINDOW: Duration = Duration::from_secs(2);

fn recent_lock(
    cell: &'static std::sync::Mutex<RecentResponses>,
) -> std::sync::MutexGuard<'static, RecentResponses> {
    cell.lock().unwrap_or_else(|e| e.into_inner())
}

impl Client {
    async fn cached_get(
        &self,
        cell: &'static std::sync::Mutex<RecentResponses>,
        path: &str,
        limit: Duration,
    ) -> Result<Response, String> {
        let res = self.request_within("GET", path, None, limit).await;
        let mut cache = recent_lock(cell);
        cache.retain(|(sock, at, _)| *sock != self.socket && at.elapsed() < PROBE_REUSE_WINDOW);
        cache.push((self.socket.clone(), Instant::now(), res.clone()));
        res
    }

    async fn take_cached_or_get(
        &self,
        cell: &'static std::sync::Mutex<RecentResponses>,
        path: &str,
        limit: Duration,
    ) -> Result<Response, String> {
        {
            let mut cache = recent_lock(cell);
            if let Some(i) = cache
                .iter()
                .position(|(sock, at, _)| *sock == self.socket && at.elapsed() < PROBE_REUSE_WINDOW)
            {
                return cache.remove(i).2;
            }
        }
        self.request_within("GET", path, None, limit).await
    }

    /// `GET /v1/setup`, remembering the outcome for the turn's capability probe.
    async fn setup_within(&self, limit: Duration) -> Result<Response, String> {
        self.cached_get(&RECENT_SETUP, "/v1/setup", limit).await
    }

    /// `/v1/setup` for the capability probe: the response model resolution just read, if it
    /// is recent, otherwise a fresh request.
    async fn take_setup_for_probe(&self, limit: Duration) -> Result<Response, String> {
        self.take_cached_or_get(&RECENT_SETUP, "/v1/setup", limit)
            .await
    }

    /// `GET /v1/health`, remembering the outcome for the turn's capability probe.
    async fn health_within(&self, limit: Duration) -> Result<Response, String> {
        self.cached_get(&RECENT_HEALTH, "/v1/health", limit).await
    }

    /// `/v1/health` read earlier in this turn and still kept for the probe, without taking it;
    /// otherwise a fresh request that is kept the same way.
    async fn peek_health_within(&self, limit: Duration) -> Result<Response, String> {
        {
            let cache = recent_lock(&RECENT_HEALTH);
            if let Some((_, _, res)) = cache
                .iter()
                .find(|(sock, at, _)| *sock == self.socket && at.elapsed() < PROBE_REUSE_WINDOW)
            {
                return res.clone();
            }
        }
        self.health_within(limit).await
    }

    /// `/v1/health` for the capability probe: the response already read for this turn, if
    /// recent, otherwise a fresh request.
    async fn take_health_for_probe(&self, limit: Duration) -> Result<Response, String> {
        self.take_cached_or_get(&RECENT_HEALTH, "/v1/health", limit)
            .await
    }
}

/// The person this planloopd works for, when it is a family member's space (`spaces`): sent to
/// exeat with every request as `X-Exeat-Person`, so exeat keeps their sandboxes, approvals,
/// allowed sites and usage apart. The owner's requests carry none, as before.
pub fn person_header() -> Option<String> {
    std::env::var(crate::spaces::EXEAT_PERSON_ENV)
        .ok()
        .filter(|p| p != crate::people::OWNER && crate::people::valid_id(p))
}

/// exeat's answer when it is about the person who asked. exeat names the family member it
/// answers for; one from before that would be reporting the owner's sign-ins, so to a family
/// member's space it says nothing (kip#137).
fn theirs(answer: Value) -> Option<Value> {
    named_for(answer, person_header().as_deref())
}

fn named_for(answer: Value, me: Option<&str>) -> Option<Value> {
    (me.is_none() || answer["person"].as_str() == me).then_some(answer)
}

#[derive(Clone)]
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
    content_length: Option<usize>,
    link: Option<String>,
    ratelimit_remaining: Option<String>,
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
        content_length: None,
        link: None,
        ratelimit_remaining: None,
    };
    for l in lines {
        let Some((name, val)) = l.split_once(':') else {
            continue;
        };
        let val = val.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "transfer-encoding" => {
                head.chunked = val.to_ascii_lowercase().contains("chunked");
            }
            "x-exeat-truncated" => {
                head.truncated = val.eq_ignore_ascii_case("true");
            }
            "content-type" => {
                head.content_type = val.to_ascii_lowercase();
            }
            "content-length" => {
                head.content_length = Some(
                    val.parse::<usize>()
                        .map_err(|_| "bad content-length from exeat".to_string())?,
                );
            }
            "link" if !val.is_empty() => match &mut head.link {
                Some(existing) => {
                    existing.push_str(", ");
                    existing.push_str(val);
                }
                None => head.link = Some(val.to_string()),
            },
            "x-ratelimit-remaining" if !val.is_empty() => {
                head.ratelimit_remaining = Some(val.to_string());
            }
            _ => {}
        }
    }
    Ok(Some(head))
}

/// Validate a `/v1/egress/github/...` request target: rejects control/whitespace bytes,
/// backslashes, encoded path separators (`%2f`/`%5c`), and literal or percent-encoded
/// dot segments (`.` / `..`) in the path portion before any `?`.
fn valid_github_egress_path(path: &str) -> bool {
    if !path.starts_with("/v1/egress/github/") || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let path_only = path.split('?').next().unwrap_or("");
    let lower = path_only.to_ascii_lowercase();
    if lower.contains('\\') || lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }
    !lower
        .split('/')
        .any(|seg| matches!(seg, "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."))
}

/// Read an HTTP/1.1 response whose body never exceeds `max_body` bytes.
async fn read_bounded_response(s: &mut UnixStream, max_body: usize) -> Result<Response, String> {
    let mut raw = Vec::new();
    let head = loop {
        if let Some(h) = parse_head(&mut raw)? {
            break h;
        }
        if raw.len() > MAX_HEAD_BYTES {
            return Err("exeat response headers too large".into());
        }
        let mut chunk = [0u8; 8192];
        let n = s
            .read(&mut chunk)
            .await
            .map_err(|e| format!("exeat: {e}"))?;
        if n == 0 {
            return Err("exeat closed the connection early".into());
        }
        raw.extend_from_slice(&chunk[..n]);
    };
    if head.content_length.is_some_and(|len| len > max_body) {
        return Err(format!("GitHub egress response exceeded {max_body} bytes"));
    }
    let mut body = Vec::new();
    if head.chunked {
        loop {
            let done = dechunk(&mut raw, &mut body)?;
            if body.len() > max_body || raw.len() > max_body.saturating_add(MAX_HEAD_BYTES) {
                return Err(format!("GitHub egress response exceeded {max_body} bytes"));
            }
            if done {
                break;
            }
            let mut chunk = [0u8; 8192];
            let n = s
                .read(&mut chunk)
                .await
                .map_err(|e| format!("exeat: {e}"))?;
            if n == 0 {
                return Err("exeat closed the connection early".into());
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    } else {
        if raw.len() > max_body {
            return Err(format!("GitHub egress response exceeded {max_body} bytes"));
        }
        body.extend_from_slice(&raw);
        loop {
            if let Some(len) = head.content_length {
                if body.len() >= len {
                    body.truncate(len);
                    break;
                }
            }
            let mut chunk = [0u8; 8192];
            let n = s
                .read(&mut chunk)
                .await
                .map_err(|e| format!("exeat: {e}"))?;
            if n == 0 {
                if head.content_length.is_some_and(|len| body.len() < len) {
                    return Err("exeat closed the connection before full body".into());
                }
                break;
            }
            if body.len().saturating_add(n) > max_body {
                return Err(format!("GitHub egress response exceeded {max_body} bytes"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    Ok(Response {
        status: head.status,
        content_type: head.content_type,
        truncated: head.truncated,
        link: head.link,
        ratelimit_remaining: head.ratelimit_remaining,
        body,
    })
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
        if let Some(p) = person_header() {
            req.push_str(&format!("X-Exeat-Person: {p}\r\n"));
        }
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
                link: head.link,
                ratelimit_remaining: head.ratelimit_remaining,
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

    /// As above, plus the agents that aren't ready, the images that need a rebuild, and whether
    /// exeat answered at least one of the two requests (a probe that got no answer is a failure
    /// and is not cached). `limit` is how long to wait: exeat asks its engine about each image,
    /// which takes seconds on a busy Mac.
    pub async fn subscription_agents_probe_uncached(&self, limit: Duration) -> SubscriptionProbe {
        let (setup_res, addons_res) = tokio::join!(
            self.request_within("GET", "/v1/setup", None, limit),
            self.request_within("GET", "/v1/addons", None, limit),
        );
        let answered = setup_res.is_ok() || addons_res.is_ok();
        let setup_ok = setup_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .and_then(|r| theirs(r.json()));
        let addons_ok = addons_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .and_then(|r| theirs(r.json()));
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
        // Nothing about this family member in either answer, so nothing to tell them.
        let unnamed = setup_ok.is_none() && addons_ok.is_none() && person_header().is_some();
        SubscriptionProbe {
            agents: parse_subscription_agents(setup_ok.as_ref(), addons_ok.as_ref()),
            gaps: if unnamed {
                Vec::new()
            } else {
                parse_subscription_gaps(setup_ok.as_ref(), addons_ok.as_ref())
            },
            outdated: parse_outdated_agents(addons_ok.as_ref()),
            agy_disabled_by_setup,
            answered,
            plans: parse_plans(setup_ok.as_ref(), addons_ok.as_ref()),
        }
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
        let setup_ok = setup_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .and_then(|r| theirs(r.json()));
        let addons_ok = addons_res
            .as_ref()
            .ok()
            .filter(|r| r.ok())
            .and_then(|r| theirs(r.json()));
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

    /// Whether exeat's `GET /v1/health` advertises the `github_egress` capability.
    pub async fn has_github_egress(&self) -> bool {
        let Ok(r) = self.health_within(HEALTH_TIMEOUT).await else {
            return false;
        };
        if !r.ok() {
            return false;
        }
        r.json()["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "github_egress"))
    }

    /// Whether exeat's `GET /v1/health` advertises `google_egress` (Gmail and Calendar). Reuses
    /// the health answer the GitHub check just read, so a turn still asks exeat once.
    pub async fn has_google_egress(&self) -> bool {
        let Ok(r) = self.peek_health_within(HEALTH_TIMEOUT).await else {
            return false;
        };
        r.ok()
            && r.json()["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|x| x == "google_egress"))
    }

    /// Bounded request to exeat's GitHub egress (`/v1/egress/github/<rest-path>` or
    /// `/v1/egress/github/graphql`). Follows no HTTP redirects, captures upstream `link` and
    /// `x-ratelimit-remaining`, and caps the body read at [`MAX_GITHUB_EGRESS_BODY`].
    pub async fn github_egress_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Response, String> {
        if !valid_github_egress_path(path) {
            return Err("invalid GitHub egress path".into());
        }
        let fut = async {
            let mut s = self.connect().await?;
            let payload = body.map(|b| b.to_string());
            let ua = concat!("planloopd/", env!("CARGO_PKG_VERSION"));
            let mut req = format!(
                "{method} {path} HTTP/1.1\r\nHost: exeat\r\nConnection: close\r\nAuthorization: Bearer {GITHUB_EGRESS_PLACEHOLDER}\r\nx-exeat-client: {CLIENT}\r\nAccept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\nUser-Agent: {ua}\r\n"
            );
            if let Some(p) = person_header() {
                req.push_str(&format!("X-Exeat-Person: {p}\r\n"));
            }
            if let Some(p) = &payload {
                req.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    p.len()
                ));
            }
            req.push_str("\r\n");
            if let Some(p) = &payload {
                req.push_str(p);
            }
            s.write_all(req.as_bytes())
                .await
                .map_err(|e| format!("exeat: {e}"))?;
            read_bounded_response(&mut s, MAX_GITHUB_EGRESS_BODY).await
        };
        tokio::time::timeout(GITHUB_EGRESS_TIMEOUT, fut)
            .await
            .map_err(|_| format!("exeat gave no answer to {method} {path}"))?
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
                    .filter_map(Value::as_str)
                    .filter(|p| client_may_use(&h, p))
                    .map(str::to_string)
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
            // A message waits on this answer, and a busy Mac is slow to give it (planloop#139).
            self.take_health_for_probe(Duration::from_secs(10)),
            self.take_setup_for_probe(Duration::from_secs(10)),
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
        let payload = if method == "GET" {
            String::new()
        } else {
            body.to_string()
        };
        let mut all: Vec<(&str, String)> = vec![
            ("Accept", "text/event-stream, application/json".into()),
            ("Content-Type", "application/json".into()),
        ];
        all.extend(headers.iter().cloned());
        self.stream_raw(method, path, &all, payload.as_bytes())
            .await
    }

    /// [`Self::stream`] with every request header given by the caller and a raw body (sent with
    /// its length, even when empty). The response's headers are kept on the [`Stream`].
    pub async fn stream_raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) -> Result<Stream, String> {
        let mut s = self.connect().await?;
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: exeat\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(p) = person_header() {
            req.push_str(&format!("X-Exeat-Person: {p}\r\n"));
        }
        for (k, v) in headers {
            if v.contains(['\r', '\n']) {
                return Err(format!("header {k} holds a line break"));
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend_from_slice(body);
        s.write_all(&bytes)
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
        let headers: Vec<(String, String)> = head_lines
            .split("\r\n")
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let retry_after = headers
            .iter()
            .find(|(k, _)| k == "retry-after")
            .map(|(_, v)| v.clone());
        Ok(Stream {
            status: head.status,
            content_type: head.content_type,
            retry_after,
            headers,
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

/// Removes a finished run's log (`DELETE /v1/sessions/{id}/log`, exeat#77). A stopped sandbox
/// can take a moment to end and answers 409 until then, so this asks again for a while. An
/// exeat without the route keeps the log, as before.
pub async fn forget_log(client: Client, id: String) {
    for _ in 0..60 {
        match client
            .request("DELETE", &format!("/v1/sessions/{id}/log"), None)
            .await
        {
            Ok(r) if r.status == 409 => {}
            Ok(_) => return,
            Err(_) => {}
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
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

/// Why one of the subscription agents a person may use (`config::SUBSCRIPTION_AGENTS`) can't
/// run right now, so an app can offer the step that fixes it instead of hiding the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionGap {
    /// Signed in, but the agent itself isn't on this Mac (exeat's `/v1/addons` says
    /// `installed: false`). A run would fail with a container error (planloop#124).
    NotAdded,
    /// Not on this Mac yet, but on its way: exeat is building it right now.
    Adding,
    /// No sign-in for it is saved (or exeat doesn't know the agent at all).
    NotSignedIn,
}

/// Whether one subscription agent is ready, from its `/v1/setup` and `/v1/addons` rows, and
/// the auth label to report. `None` gap means ready.
fn subscription_readiness(
    s_row: Option<&Value>,
    a_row: Option<&Value>,
) -> (Option<SubscriptionGap>, String) {
    let (signed_in, auth) = if let Some(s) = s_row {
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
        // Without a setup row, `installed` must be reported as true (older behaviour).
        let installed = a["installed"].as_bool() == Some(true);
        // exeat's own agents say whether the subscription is signed in; `signed_in` is their
        // API key (planloop#139).
        let signed_in = a["subscription_signed_in"]
            .as_bool()
            .or_else(|| a["signed_in"].as_bool())
            == Some(true);
        let auth_str = a["auth"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("subscription");
        if signed_in && !installed {
            return (Some(not_added(a)), auth_str.to_string());
        }
        (signed_in, auth_str.to_string())
    } else {
        (false, String::new())
    };
    if !signed_in {
        return (Some(SubscriptionGap::NotSignedIn), auth);
    }
    // Signed in, but `/v1/addons` says its image isn't on this Mac: not ready (planloop#124).
    // An unknown `installed` (no container engine to ask) doesn't block it.
    if let Some(a) = a_row.filter(|a| a["installed"].as_bool() == Some(false)) {
        return (Some(not_added(a)), auth);
    }
    (None, auth)
}

fn not_added(a_row: &Value) -> SubscriptionGap {
    if a_row["build"]["state"].as_str() == Some("building") {
        SubscriptionGap::Adding
    } else {
        SubscriptionGap::NotAdded
    }
}

/// The subscription agents a person may use that can't run right now, and why, in
/// `config::SUBSCRIPTION_AGENTS` order. Every agent not in `parse_subscription_agents` is here.
pub fn parse_subscription_gaps(
    setup: Option<&Value>,
    addons: Option<&Value>,
) -> Vec<(String, SubscriptionGap)> {
    let setup_agents = setup.and_then(|s| s["agents"].as_array());
    let addon_agents = addons.and_then(|a| a["agents"].as_array());
    crate::config::SUBSCRIPTION_AGENTS
        .iter()
        .filter_map(|&id| {
            let s_row =
                setup_agents.and_then(|arr| arr.iter().find(|r| r["name"].as_str() == Some(id)));
            let a_row =
                addon_agents.and_then(|arr| arr.iter().find(|r| r["name"].as_str() == Some(id)));
            subscription_readiness(s_row, a_row)
                .0
                .map(|gap| (id.to_string(), gap))
        })
        .collect()
}

/// Every plan in `config::SUBSCRIPTION_AGENTS` order, or none when neither answer is about this
/// person. `can_sign_in` is newer than the rest: without it, every agent exeat runs can be.
fn parse_plans(setup: Option<&Value>, addons: Option<&Value>) -> Vec<PlanRow> {
    if setup.is_none() && addons.is_none() {
        return Vec::new();
    }
    let row = |v: Option<&Value>, id: &str| {
        v.and_then(|v| v["agents"].as_array())
            .and_then(|a| a.iter().find(|r| r["name"].as_str() == Some(id)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    crate::config::SUBSCRIPTION_AGENTS
        .iter()
        .map(|&id| {
            let (s, a) = (row(setup, id), row(addons, id));
            let signed_in = s["subscription_signed_in"]
                .as_bool()
                .or_else(|| a["subscription_signed_in"].as_bool())
                // Grok's, for the owner: exeat says it in `auth`.
                .unwrap_or_else(|| s["auth"].as_str() == Some("subscription"));
            PlanRow {
                id: id.to_string(),
                signed_in,
                installed: a["installed"].as_bool(),
                building: a["build"]["state"].as_str() == Some("building"),
                can_sign_in: a["can_sign_in"]
                    .as_bool()
                    .unwrap_or_else(|| s["available"].as_bool() != Some(false)),
            }
        })
        .collect()
}

/// exeat's own agents that `/v1/addons` marks `outdated`.
pub fn parse_outdated_agents(addons: Option<&Value>) -> Vec<OutdatedAgent> {
    addons
        .and_then(|a| a["agents"].as_array())
        .into_iter()
        .flatten()
        .filter(|r| r["outdated"].as_bool() == Some(true))
        .filter_map(|r| {
            Some(OutdatedAgent {
                id: r["name"].as_str()?.to_string(),
                building: r["build"]["state"].as_str() == Some("building"),
            })
        })
        .collect()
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

        let (gap, auth) = subscription_readiness(s_row, a_row);
        let usable = gap.is_none();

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
    fn an_answer_about_someone_else_says_nothing_to_a_family_member() {
        use serde_json::json;
        let old = json!({"agents": [{"name": "claude", "subscription_signed_in": true}]});
        let mut sams = old.clone();
        sams["person"] = json!("p_sam1");
        assert!(
            named_for(old.clone(), None).is_some(),
            "the owner's, as ever"
        );
        assert!(named_for(old, Some("p_sam1")).is_none());
        assert!(named_for(sams.clone(), Some("p_alex1")).is_none());
        assert!(named_for(sams, Some("p_sam1")).is_some());
    }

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

#[cfg(test)]
mod github_egress_tests {
    use super::*;
    use tokio::net::UnixListener;

    async fn one_shot_server(raw_response: Vec<u8>) -> (tempfile::TempDir, Client) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("exeat.sock");
        let l = UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut req = [0u8; 4096];
                let _ = s.read(&mut req).await;
                let _ = s.write_all(&raw_response).await;
                let _ = s.shutdown().await;
            }
        });
        (dir, Client { socket: sock })
    }

    #[tokio::test]
    async fn github_egress_enforces_max_body_and_no_redirects() {
        // Content-Length exceeding MAX_GITHUB_EGRESS_BODY is rejected immediately.
        let header_too_big = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_GITHUB_EGRESS_BODY + 1
        );
        let (_d1, c1) = one_shot_server(header_too_big.into_bytes()).await;
        let err = c1
            .github_egress_request("GET", "/v1/egress/github/users/dana", None)
            .await
            .err()
            .expect("must reject oversized Content-Length");
        assert!(err.contains("exceeded"), "{err}");

        // Streamed body without Content-Length exceeding MAX_GITHUB_EGRESS_BODY is also rejected.
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n".to_vec();
        raw.resize(raw.len() + MAX_GITHUB_EGRESS_BODY + 100, b'a');
        let (_d2, c2) = one_shot_server(raw).await;
        let err = c2
            .github_egress_request("GET", "/v1/egress/github/users/dana", None)
            .await
            .err()
            .expect("must reject oversized streamed body");
        assert!(err.contains("exceeded"), "{err}");

        // Redirects (302) are never followed: returned directly as status 302.
        let redirect =
            b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec();
        let (_d3, c3) = one_shot_server(redirect).await;
        let res = c3
            .github_egress_request("GET", "/v1/egress/github/users/dana", None)
            .await
            .unwrap();
        assert_eq!(res.status, 302);
    }

    #[tokio::test]
    async fn github_egress_captures_case_insensitive_headers_and_checks_capability() {
        let raw = b"HTTP/1.1 200 OK\r\nLiNk: <https://api.github.com/orgs/acme/projectsV2?after=AbC>; rel=\"next\"\r\nX-RateLimit-Remaining: 42\r\nContent-Length: 2\r\n\r\n[]".to_vec();
        let (_d1, c1) = one_shot_server(raw).await;
        let res = c1
            .github_egress_request("GET", "/v1/egress/github/orgs/acme/projectsV2", None)
            .await
            .unwrap();
        assert_eq!(
            res.link.as_deref(),
            Some("<https://api.github.com/orgs/acme/projectsV2?after=AbC>; rel=\"next\"")
        );
        assert_eq!(res.ratelimit_remaining.as_deref(), Some("42"));

        let health_yes = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 48\r\n\r\n{\"ok\":true,\"capabilities\":[\"egress.v1\",\"github_egress\"]}".to_vec();
        // Recompute exact length cleanly:
        let body_yes = br#"{"ok":true,"capabilities":["egress.v1","github_egress"]}"#;
        let mut resp_yes = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body_yes.len()
        )
        .into_bytes();
        resp_yes.extend_from_slice(body_yes);
        let _ = health_yes;
        let (_d2, c2) = one_shot_server(resp_yes).await;
        assert!(c2.has_github_egress().await);

        let body_no = br#"{"ok":true,"capabilities":["egress.v1"]}"#;
        let mut resp_no = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body_no.len()
        )
        .into_bytes();
        resp_no.extend_from_slice(body_no);
        let (_d3, c3) = one_shot_server(resp_no).await;
        assert!(!c3.has_github_egress().await);
    }

    #[test]
    fn parse_head_rejects_malformed_or_overflowing_content_length() {
        for cl in ["not-a-number", "999999999999999999999999999999", "-5"] {
            let mut raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {cl}\r\n\r\n").into_bytes();
            let err = parse_head(&mut raw)
                .err()
                .expect("should reject invalid content-length");
            assert!(err.contains("content-length"), "{err}");
        }
    }

    #[tokio::test]
    async fn read_bounded_response_rejects_premature_eof_before_content_length() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("trunc.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{\"ok\":true}")
                .await;
        });
        let client = Client { socket: sock };
        let err = client
            .github_egress_request("GET", "/v1/egress/github/users/dana/orgs", None)
            .await
            .err()
            .expect("should reject truncated body");
        assert!(err.contains("before full body"), "{err}");
        srv.await.unwrap();
    }

    #[test]
    fn valid_github_egress_path_rejects_encoded_separators_and_dot_segments() {
        assert!(valid_github_egress_path(
            "/v1/egress/github/orgs/acme/repos?per_page=100"
        ));
        assert!(valid_github_egress_path("/v1/egress/github/graphql"));
        for bad in [
            "/v1/egress/github/orgs/acme/%2e%2e%2fusers/dana",
            "/v1/egress/github/orgs/acme/%2Fusers/dana",
            "/v1/egress/github/orgs/acme/%5cusers/dana",
            "/v1/egress/github/orgs/../users/dana",
            "/v1/egress/github/orgs/%2e/users/dana",
            "/v1/egress/other/foo",
        ] {
            assert!(!valid_github_egress_path(bad), "should reject {bad}");
        }
    }
}
