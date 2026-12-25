//! Tide-minimal: stream a chat completion from an OpenAI-compatible `/v1/chat/completions`.
//!
//! Local aliases: no Authorization header is ever sent, the HTTP client has no TLS, and system
//! proxies are ignored, so they can only reach plain-http loopback endpoints (Ollama,
//! mlx_lm.server, LM Studio).
//!
//! `via: exeat` aliases (M5): the call goes over the exeat Unix socket to exeat's egress (E1),
//! with a fixed placeholder credential that exeat swaps for the real key. Planloop never holds
//! a key. OpenAI and xAI use chat/completions; Anthropic goes through a small Messages adapter.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::Resolved;

#[derive(Debug, Clone)]
pub struct Outcome {
    pub content: String,
    /// What the model shared of its thinking, apart from its answer. Empty for most.
    pub thoughts: String,
    /// Splits `<think>` out of the answer while it streams.
    split: ThinkSplit,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated: bool,
    /// The part of `input_tokens` the provider read from its cache, and the part it stored.
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    /// The USD cost the provider reported (OpenRouter's `usage.cost`), else for Claude's own API
    /// what the tokens come to at its prices, cached ones at theirs.
    pub cost_usd: Option<f64>,
    pub ms: u64,
    pub finish_reason: Option<String>,
    /// Native OpenAI-style tool calls, in order. Empty when the model just answered.
    pub tool_calls: Vec<ToolCall>,
}

impl Outcome {
    fn new() -> Self {
        Self {
            content: String::new(),
            thoughts: String::new(),
            split: ThinkSplit::default(),
            input_tokens: 0,
            output_tokens: 0,
            estimated: true,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: None,
            ms: 0,
            finish_reason: None,
            tool_calls: Vec::new(),
        }
    }

    /// A piece of the answer as the model sent it: its thinking is kept apart, the rest is
    /// passed on.
    fn answer(&mut self, piece: &str, on_delta: &mut impl FnMut(&str)) {
        let shown = self.split.push(piece, &mut self.thoughts);
        self.show(&shown, on_delta);
    }

    /// The answer is complete.
    fn answered(&mut self, on_delta: &mut impl FnMut(&str)) {
        let shown = self.split.finish(&mut self.thoughts);
        self.show(&shown, on_delta);
        // Some servers leave the opening tag out: what comes before a closing tag on a line of
        // its own is thinking too. It has streamed by now; the finished reply replaces it.
        if let Some((before, after)) = self.content.split_once("</think>\n") {
            if self.thoughts.is_empty() && !before.contains("<think") && !after.trim().is_empty() {
                let (before, after) = (before.trim().to_string(), after.trim_start().to_string());
                self.thoughts = before;
                self.content = after;
            }
        }
        // Thinking that never ended, and no answer after it: it's all there is to show.
        if self.split.unclosed && self.content.trim().is_empty() && self.tool_calls.is_empty() {
            let all = std::mem::take(&mut self.thoughts);
            self.show(&all, on_delta);
        }
    }

    fn show(&mut self, text: &str, on_delta: &mut impl FnMut(&str)) {
        if !text.is_empty() {
            self.content.push_str(text);
            on_delta(text);
        }
    }
}

/// Takes `<think>…</think>` (or `<thinking>`) out of the start of a model's answer, however
/// the stream cuts it. Only at the start: a reply that talks about the tag keeps it.
#[derive(Debug, Clone, Default)]
struct ThinkSplit {
    state: Think,
    held: String,
    unclosed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Think {
    /// Nothing but white space so far, or the start of a tag.
    #[default]
    Start,
    /// Inside, until this tag.
    Inside(&'static str),
    /// After the thinking: white space before the answer is dropped.
    After,
    Answer,
}

const THINK_TAGS: [(&str, &str); 2] = [("<think>", "</think>"), ("<thinking>", "</thinking>")];

impl ThinkSplit {
    fn push(&mut self, piece: &str, thoughts: &mut String) -> String {
        if self.state == Think::Answer {
            return piece.to_string();
        }
        self.held.push_str(piece);
        loop {
            match self.state {
                Think::Start => {
                    let t = self.held.trim_start();
                    if let Some((open, close)) =
                        THINK_TAGS.iter().find(|(open, _)| t.starts_with(open))
                    {
                        self.held = t[open.len()..].to_string();
                        self.state = Think::Inside(close);
                    } else if THINK_TAGS.iter().any(|(open, _)| open.starts_with(t)) {
                        return String::new(); // white space, or a tag cut in two
                    } else {
                        self.state = Think::Answer;
                        return std::mem::take(&mut self.held);
                    }
                }
                Think::Inside(close) => {
                    let Some(at) = self.held.find(close) else {
                        // Keep back only what could be the start of the closing tag.
                        let keep = (1..close.len())
                            .rev()
                            .find(|n| self.held.ends_with(&close[..*n]))
                            .unwrap_or(0);
                        thoughts.push_str(&self.held[..self.held.len() - keep]);
                        self.held.drain(..self.held.len() - keep);
                        return String::new();
                    };
                    thoughts.push_str(&self.held[..at]);
                    self.held.drain(..at + close.len());
                    self.state = Think::After;
                }
                Think::After => {
                    let t = self.held.trim_start();
                    if t.is_empty() {
                        self.held.clear();
                        return String::new();
                    }
                    let shown = t.to_string();
                    self.held.clear();
                    self.state = Think::Answer;
                    return shown;
                }
                Think::Answer => return std::mem::take(&mut self.held),
            }
        }
    }

    fn finish(&mut self, thoughts: &mut String) -> String {
        let held = std::mem::take(&mut self.held);
        match self.state {
            Think::Inside(_) => {
                thoughts.push_str(&held);
                self.unclosed = true;
                String::new()
            }
            _ => held,
        }
    }
}

/// Thinking a server sends beside the answer: `reasoning` (OpenRouter), `reasoning_content`
/// (many OpenAI-style servers), or OpenRouter's `reasoning_details`. A server that sends more
/// than one says the same thing in each, so the first one there counts.
fn reasoning(message: &Value) -> String {
    for k in ["reasoning", "reasoning_content"] {
        if let Some(t) = message[k].as_str().filter(|t| !t.is_empty()) {
            return t.to_string();
        }
    }
    message["reasoning_details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["text"].as_str().or_else(|| d["summary"].as_str()))
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCall {
    /// The function name as the model sent it (`musterbook__memory__search`).
    pub name: String,
    /// The arguments as the model sent them: a JSON object as text (may be invalid).
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    /// Could not connect at all; the next fallback alias may work.
    Connect(String),
    Status(u16, String),
    /// A plan's agent wasn't started on this Mac, so no model service saw the request. The
    /// words say so themselves (shipyard-media/kip#237).
    NotStarted(String),
    Stream(String),
    Cancelled,
    /// exeat refused the call (403 `egress_denied`). Never retried.
    EgressDenied {
        code: String,
        message: String,
    },
    /// exeat's daily cap is reached (429 `egress_cap_exceeded`). Never retried.
    CapReached {
        code: String,
        limit: String,
        used: String,
        resets_at: String,
        retry_after: Option<String>,
    },
    /// exeat could not reach the provider (502 `egress_upstream`).
    Upstream {
        code: String,
        message: String,
    },
    /// plan.done refused the same step for the same reason too many times in a row.
    StepStuck(String),
    /// The run ended early (`long_run`): out of usage or room, repeating itself, …
    Stopped(crate::long_run::Stop),
}

impl ModelError {
    /// A short machine reason for the trace (`egress_denied:model_not_allowed`).
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::EgressDenied { code, .. } => Some(format!("egress_denied:{code}")),
            Self::CapReached { code, .. } => Some(format!("egress_cap_exceeded:{code}")),
            Self::Upstream { code, .. } => Some(format!("egress_upstream:{code}")),
            Self::StepStuck(_) => Some("step_refused_repeatedly".into()),
            Self::Stopped(s) => Some(format!("stopped_early:{}", s.why())),
            _ => None,
        }
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "cannot reach the model server: {e}"),
            Self::Status(s, b) => write!(f, "model server answered {s}: {b}"),
            Self::NotStarted(e) | Self::StepStuck(e) => write!(f, "{e}"),
            Self::Stopped(s) => write!(f, "{}", s.words()),
            Self::Stream(e) => write!(f, "model stream failed: {e}"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::EgressDenied { code, message } => {
                write!(f, "exeat egress refused the call ({code}): {message}")
            }
            Self::CapReached {
                code,
                limit,
                used,
                resets_at,
                retry_after,
            } => {
                write!(f, "exeat's {code} cap is reached (used {used} of {limit}); it resets at {resets_at}")?;
                if let Some(r) = retry_after {
                    write!(f, " (Retry-After {r}s)")?;
                }
                write!(f, ". Not retried.")
            }
            Self::Upstream { code, message } => write!(
                f,
                "exeat could not reach the provider ({code}){}",
                if message.is_empty() {
                    String::new()
                } else {
                    format!(": {message}")
                }
            ),
        }
    }
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("http client")
}

const IDLE: Duration = Duration::from_secs(300); // first token from a cold local model can be slow

/// Stream one completion. `on_delta` gets each content fragment as it arrives.
pub async fn stream_chat(
    http: &reqwest::Client,
    target: &Resolved,
    messages: &[Value],
    tools: &[Value],
    cancel: &CancellationToken,
    on_delta: impl FnMut(&str),
) -> Result<Outcome, ModelError> {
    stream_chat_in(http, target, messages, tools, None, cancel, on_delta).await
}

/// `stream_chat` for a call that more of the same follow: with a `session`
/// (`prompt_cache::session`), the provider is asked to keep the prompt for the next one.
pub async fn stream_chat_in(
    http: &reqwest::Client,
    target: &Resolved,
    messages: &[Value],
    tools: &[Value],
    session: Option<&str>,
    cancel: &CancellationToken,
    mut on_delta: impl FnMut(&str),
) -> Result<Outcome, ModelError> {
    if let Some(p) = target.egress.as_deref() {
        return stream_egress(p, target, messages, tools, session, cancel, &mut on_delta).await;
    }
    let url = format!("{}/chat/completions", target.base_url.trim_end_matches('/'));
    let started = Instant::now();
    let mut body = json!({
        "model": target.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    let mut resp = send(http, &url, &body, cancel).await?;
    if matches!(resp.status().as_u16(), 400 | 422) {
        // Some servers reject stream_options. Retry once without it.
        body.as_object_mut().unwrap().remove("stream_options");
        resp = send(http, &url, &body, cancel).await?;
    }
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        let text = planloop_contract::redact_secrets(&text.chars().take(300).collect::<String>());
        return Err(ModelError::Status(status, text));
    }
    let is_json = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));

    let mut out = Outcome::new();
    if is_json {
        // A server that ignored stream:true.
        let v: Value = resp
            .json()
            .await
            .map_err(|e| ModelError::Stream(e.to_string()))?;
        apply_chunk(&v, &mut out, &mut on_delta, true)?;
    } else {
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        'outer: loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(ModelError::Cancelled),
                n = tokio::time::timeout(IDLE, stream.next()) => n,
            };
            let chunk = match next {
                Err(_) => {
                    return Err(ModelError::Stream(format!(
                        "no data for {}s",
                        IDLE.as_secs()
                    )))
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ModelError::Stream(e.to_string())),
                Ok(Some(Ok(c))) => c,
            };
            buf.extend_from_slice(&chunk);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    break 'outer;
                }
                let v: Value = serde_json::from_str(data)
                    .map_err(|e| ModelError::Stream(format!("bad chunk: {e}")))?;
                apply_chunk(&v, &mut out, &mut on_delta, false)?;
            }
        }
    }
    out.answered(&mut on_delta);
    out.tool_calls.retain(|c| !c.name.is_empty());
    if out.estimated {
        let prompt_chars: usize = messages.iter().map(crate::attachments::text_len).sum();
        out.input_tokens = (prompt_chars / 4) as u64;
        out.output_tokens = ((out.content.len() + out.thoughts.len()) / 4) as u64;
    }
    out.ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

async fn send(
    http: &reqwest::Client,
    url: &str,
    body: &Value,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ModelError> {
    let req = http.post(url).json(body).send();
    tokio::select! {
        _ = cancel.cancelled() => Err(ModelError::Cancelled),
        r = req => r.map_err(|e| {
            if e.is_connect() { ModelError::Connect(e.to_string()) } else { ModelError::Stream(e.to_string()) }
        }),
    }
}

/// The most tool calls one model response may carry (and the highest streamed index plus one).
const MAX_TOOL_CALLS: usize = 64;

fn apply_chunk(
    v: &Value,
    out: &mut Outcome,
    on_delta: &mut impl FnMut(&str),
    whole: bool,
) -> Result<(), ModelError> {
    if let Some(err) = v.get("error") {
        let msg = err["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(ModelError::Stream(planloop_contract::redact_secrets(&msg)));
    }
    if let Some(choice) = v["choices"].get(0) {
        let piece = if whole {
            &choice["message"]["content"]
        } else {
            &choice["delta"]["content"]
        };
        if let Some(s) = piece.as_str() {
            out.answer(s, on_delta);
        }
        out.thoughts.push_str(&reasoning(if whole {
            &choice["message"]
        } else {
            &choice["delta"]
        }));
        let calls = if whole {
            &choice["message"]["tool_calls"]
        } else {
            &choice["delta"]["tool_calls"]
        };
        for (n, c) in calls.as_array().into_iter().flatten().enumerate() {
            // Streamed calls arrive in fragments keyed by `index`; a whole message lists them.
            let i = if whole {
                n
            } else {
                c["index"].as_u64().unwrap_or(n as u64) as usize
            };
            // The index comes off the wire: a huge one must not grow the vector without bound.
            if i >= MAX_TOOL_CALLS {
                return Err(ModelError::Stream(
                    "tool call index out of range".to_string(),
                ));
            }
            while out.tool_calls.len() <= i {
                out.tool_calls.push(ToolCall::default());
            }
            let slot = &mut out.tool_calls[i];
            if let Some(name) = c["function"]["name"].as_str() {
                slot.name.push_str(name);
            }
            match &c["function"]["arguments"] {
                Value::String(a) => slot.arguments.push_str(a),
                Value::Null => {}
                other => slot.arguments.push_str(&other.to_string()), // some servers send an object
            }
        }
        if let Some(r) = choice["finish_reason"].as_str() {
            out.finish_reason = Some(r.to_string());
        }
    }
    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        if let (Some(i), Some(o)) = (u["prompt_tokens"].as_u64(), u["completion_tokens"].as_u64()) {
            out.input_tokens = i;
            out.output_tokens = o;
            out.estimated = false;
        }
        let details = &u["prompt_tokens_details"];
        if let Some(n) = details["cached_tokens"].as_u64() {
            out.cached_tokens = n;
        }
        if let Some(n) = details["cache_write_tokens"].as_u64() {
            out.cache_write_tokens = n;
        }
        if let Some(cost) = u
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            out.cost_usd = Some(cost);
        }
    }
    Ok(())
}

// ---------- M5: frontier models through exeat egress (E1) ----------

/// The exact placeholder exeat expects for each provider. Not a key: exeat swaps in the real
/// one, and refuses anything else with `403 bad_credential`.
pub fn egress_headers(provider: &str) -> Vec<(&'static str, String)> {
    let mut h = vec![("x-exeat-client", crate::exeat::CLIENT.to_string())];
    match provider {
        "anthropic" => {
            h.push(("x-api-key", "exeat-egress-anthropic-placeholder".into()));
            h.push(("anthropic-version", "2023-06-01".into()));
        }
        p if !p.is_empty() => h.push((
            "Authorization",
            format!("Bearer exeat-egress-{p}-placeholder"),
        )),
        _ => {}
    }
    h
}

/// The egress path for a chat call. Anthropic has no chat/completions route at exeat, so it
/// goes to Messages through the adapter below.
pub fn egress_path(provider: &str) -> String {
    match provider {
        "anthropic" => "/v1/egress/anthropic/v1/messages".into(),
        p => format!("/v1/egress/{p}/v1/chat/completions"),
    }
}

/// Map exeat's own egress errors; anything else is the upstream's answer, passed through.
fn egress_error(status: u16, text: &str, retry_after: Option<String>) -> ModelError {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let e = &v["error"];
    let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
    match (status, e["type"].as_str()) {
        (403, Some("egress_denied")) => ModelError::EgressDenied {
            code: s("code"),
            message: planloop_contract::redact_secrets(&s("message")),
        },
        (429, Some("egress_cap_exceeded")) => ModelError::CapReached {
            code: s("code"),
            limit: e["limit"].to_string(),
            used: e["used"].to_string(),
            resets_at: s("resets_at"),
            retry_after,
        },
        (_, Some("egress_upstream")) => ModelError::Upstream {
            code: s("code"),
            message: planloop_contract::redact_secrets(&s("message")),
        },
        _ => ModelError::Status(
            status,
            planloop_contract::redact_secrets(&text.chars().take(300).collect::<String>()),
        ),
    }
}

/// OpenAI-style messages and tools to an Anthropic Messages request body.
pub fn to_anthropic(model: &str, messages: &[Value], tools: &[Value]) -> Value {
    let mut system: Vec<String> = Vec::new();
    let mut system_mark = Value::Null;
    let mut out: Vec<Value> = Vec::new();
    let mut push = |role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut().filter(|m| m["role"] == role) {
            last["content"].as_array_mut().unwrap().extend(blocks);
        } else {
            out.push(json!({"role": role, "content": blocks}));
        }
    };
    for m in messages {
        // A marked message has its text in one part (`prompt_cache`).
        let part = &m["content"][0];
        let mark = &part["cache_control"];
        let text = m["content"]
            .as_str()
            .or(part["text"].as_str())
            .unwrap_or("");
        match m["role"].as_str() {
            Some("system") => {
                system.push(text.to_string());
                if !mark.is_null() {
                    system_mark = mark.clone();
                }
            }
            // A message with pictures: OpenAI-style parts to Anthropic blocks.
            Some("user") if m["content"].is_array() => push(
                "user",
                m["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(anthropic_part)
                    .collect(),
            ),
            Some("user") => push(
                "user",
                if text.is_empty() {
                    vec![]
                } else {
                    vec![json!({"type": "text", "text": text})]
                },
            ),
            Some("assistant") => {
                let mut blocks = Vec::new();
                if !text.trim().is_empty() {
                    blocks.push(marked(json!({"type": "text", "text": text}), mark));
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let input: Value = c["function"]["arguments"]
                        .as_str()
                        .and_then(|a| serde_json::from_str(a).ok())
                        .filter(|v: &Value| v.is_object())
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({"type": "tool_use", "id": c["id"], "name": c["function"]["name"], "input": input}));
                }
                push("assistant", blocks);
            }
            Some("tool") => push(
                "user",
                vec![marked(
                    json!({"type": "tool_result", "tool_use_id": m["tool_call_id"], "content": text}),
                    mark,
                )],
            ),
            _ => {}
        }
    }
    let mut body = json!({"model": model, "max_tokens": ANTHROPIC_MAX_TOKENS, "messages": out, "stream": true});
    if !system.is_empty() {
        let text = system.join("\n\n");
        body["system"] = if system_mark.is_null() {
            json!(text)
        } else {
            json!([marked(json!({"type": "text", "text": text}), &system_mark)])
        };
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools
            .iter()
            .map(|t| json!({
                "name": t["function"]["name"],
                "description": t["function"]["description"],
                "input_schema": t["function"]["parameters"],
            }))
            .collect::<Vec<_>>());
    }
    body
}

/// `block` with a cache mark, when there is one.
fn marked(mut block: Value, mark: &Value) -> Value {
    if !mark.is_null() {
        block["cache_control"] = mark.clone();
    }
    block
}

/// One OpenAI-style content part as an Anthropic block: text, or a `data:` URL picture.
fn anthropic_part(p: &Value) -> Option<Value> {
    let block = match p["type"].as_str()? {
        "text" => {
            let t = p["text"].as_str()?;
            (!t.is_empty()).then(|| json!({"type": "text", "text": t}))
        }
        "image_url" => {
            let url = p["image_url"]["url"].as_str()?;
            let (head, data) = url.strip_prefix("data:")?.split_once(',')?;
            let media = head.strip_suffix(";base64")?;
            Some(
                json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}}),
            )
        }
        _ => None,
    }?;
    Some(marked(block, &p["cache_control"]))
}

const ANTHROPIC_MAX_TOKENS: u64 = 4096;

/// One Anthropic Messages stream event.
fn apply_anthropic(
    v: &Value,
    out: &mut Outcome,
    blocks: &mut std::collections::HashMap<u64, usize>,
    on_delta: &mut impl FnMut(&str),
) -> Result<(), ModelError> {
    match v["type"].as_str() {
        Some("message_start") => {
            let u = &v["message"]["usage"];
            if let Some(i) = u["input_tokens"].as_u64() {
                // exeat counts cache-creation and cache-read tokens as input, so do the same:
                // the trace totals then agree with exeat's daily caps.
                out.cache_write_tokens = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                out.cached_tokens = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                out.input_tokens = i + out.cache_write_tokens + out.cached_tokens;
                out.estimated = false;
            }
            if let Some(o) = u["output_tokens"].as_u64() {
                out.output_tokens = o;
            }
        }
        Some("content_block_start") => {
            let b = &v["content_block"];
            if b["type"] == "tool_use" {
                out.tool_calls.push(ToolCall {
                    name: b["name"].as_str().unwrap_or("").to_string(),
                    arguments: String::new(),
                });
                blocks.insert(v["index"].as_u64().unwrap_or(0), out.tool_calls.len() - 1);
            } else if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                out.answer(t, on_delta);
            } else if let Some(t) = b["thinking"].as_str() {
                out.thoughts.push_str(t);
            }
        }
        Some("content_block_delta") => {
            let d = &v["delta"];
            match d["type"].as_str() {
                Some("text_delta") => {
                    if let Some(t) = d["text"].as_str().filter(|t| !t.is_empty()) {
                        out.answer(t, on_delta);
                    }
                }
                Some("thinking_delta") => {
                    out.thoughts.push_str(d["thinking"].as_str().unwrap_or(""));
                }
                Some("input_json_delta") => {
                    if let Some(i) = blocks.get(&v["index"].as_u64().unwrap_or(0)) {
                        out.tool_calls[*i]
                            .arguments
                            .push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                }
                _ => {}
            }
        }
        Some("message_delta") => {
            if let Some(r) = v["delta"]["stop_reason"].as_str() {
                out.finish_reason = Some(r.to_string());
            }
            if let Some(o) = v["usage"]["output_tokens"].as_u64() {
                out.output_tokens = o;
                out.estimated = false;
            }
        }
        Some("error") => {
            let msg = v["error"]["message"].as_str().unwrap_or("unknown error");
            return Err(ModelError::Stream(planloop_contract::redact_secrets(msg)));
        }
        _ => {}
    }
    Ok(())
}

/// Stream one completion through exeat's egress over the exeat socket. 403 and 429 are
/// never retried; a socket that does not answer is `Connect`, so a fallback alias may run.
async fn stream_egress(
    provider: &str,
    target: &Resolved,
    messages: &[Value],
    tools: &[Value],
    session: Option<&str>,
    cancel: &CancellationToken,
    on_delta: &mut impl FnMut(&str),
) -> Result<Outcome, ModelError> {
    let started = Instant::now();
    let client = crate::exeat::Client::from_env()
        .ok_or_else(|| ModelError::Connect("no HOME and no EXEAT_SOCKET".into()))?;
    let anthropic = provider == "anthropic";
    let body = |session: Option<&str>| {
        let marks = session.filter(|_| crate::prompt_cache::asks(provider, &target.model));
        let marks = marks.map(|_| crate::prompt_cache::mark(messages));
        let messages = marks.as_deref().unwrap_or(messages);
        if anthropic {
            return to_anthropic(&target.model, messages, tools);
        }
        let mut b = json!({"model": target.model, "messages": messages, "stream": true, "stream_options": {"include_usage": true}});
        if !tools.is_empty() {
            b["tools"] = json!(tools);
        }
        if let Some(s) = session.filter(|_| provider == "openrouter") {
            b["session_id"] = json!(s);
        }
        b
    };
    let headers = egress_headers(provider);
    let path = egress_path(provider);
    let mut session = session;
    let mut resp = loop {
        let body = body(session);
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(ModelError::Cancelled),
            r = client.stream("POST", &path, &headers, &body) => r.map_err(ModelError::Connect)?,
        };
        if (200..300).contains(&resp.status) {
            break resp;
        }
        let (status, retry) = (resp.status, resp.retry_after.clone());
        let text = resp.text().await;
        if session.take().is_some() && crate::prompt_cache::refused(status, &text) {
            continue;
        }
        return Err(egress_error(status, &text, retry));
    };
    let mut out = Outcome::new();
    let mut blocks = std::collections::HashMap::new();
    if resp.content_type.starts_with("application/json") {
        let text = resp.text().await;
        let v: Value =
            serde_json::from_str(&text).map_err(|e| ModelError::Stream(e.to_string()))?;
        if anthropic {
            // a whole Messages response
            for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
                apply_anthropic(
                    &json!({"type": "content_block_start", "index": i, "content_block": b}),
                    &mut out,
                    &mut blocks,
                    on_delta,
                )?;
                if b["type"] == "tool_use" {
                    out.tool_calls.last_mut().unwrap().arguments = b["input"].to_string();
                }
            }
            apply_anthropic(
                &json!({"type": "message_start", "message": {"usage": v["usage"]}}),
                &mut out,
                &mut blocks,
                on_delta,
            )?;
        } else {
            apply_chunk(&v, &mut out, on_delta, true)?;
        }
    } else {
        let mut buf: Vec<u8> = Vec::new();
        'outer: loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(ModelError::Cancelled),
                n = tokio::time::timeout(IDLE, resp.next()) => n,
            };
            let chunk = match next {
                Err(_) => {
                    return Err(ModelError::Stream(format!(
                        "no data for {}s",
                        IDLE.as_secs()
                    )))
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ModelError::Stream(e)),
                Ok(Some(Ok(c))) => c,
            };
            buf.extend_from_slice(&chunk);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    break 'outer;
                }
                let v: Value = serde_json::from_str(data)
                    .map_err(|e| ModelError::Stream(format!("bad chunk: {e}")))?;
                if anthropic {
                    apply_anthropic(&v, &mut out, &mut blocks, on_delta)?;
                    if v["type"] == "message_stop" {
                        break 'outer;
                    }
                } else {
                    apply_chunk(&v, &mut out, on_delta, false)?;
                }
            }
        }
    }
    out.answered(on_delta);
    out.tool_calls.retain(|c| !c.name.is_empty());
    if out.estimated {
        let prompt_chars: usize = messages.iter().map(crate::attachments::text_len).sum();
        out.input_tokens = (prompt_chars / 4) as u64;
        out.output_tokens = ((out.content.len() + out.thoughts.len()) / 4) as u64;
    }
    if anthropic && !out.estimated {
        out.cost_usd = crate::usage::claude_cost_usd(
            &target.model,
            out.input_tokens,
            out.cached_tokens,
            out.cache_write_tokens,
            out.output_tokens,
        );
    }
    out.ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

/// Curated fallback models per known egress provider when the provider's `/v1/models`
/// endpoint is unavailable or returns no usable chat models.
pub fn fallback_provider_models(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &["claude-opus-4-5", "claude-sonnet-4-5", "claude-haiku-4-5"],
        "openai" => &[
            "gpt-5.2",
            "gpt-5.1",
            "gpt-5-mini",
            "gpt-4.1",
            "o3",
            "o4-mini",
        ],
        "xai" => &["grok-4", "grok-4-fast", "grok-3", "grok-3-mini"],
        "gemini" => &["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"],
        "groq" => &[
            "llama-3.3-70b-versatile",
            "qwen/qwen3-32b",
            "openai/gpt-oss-120b",
        ],
        "openrouter" => &[
            "anthropic/claude-sonnet-4.5",
            "openai/gpt-5.2",
            "x-ai/grok-4",
            "google/gemini-2.5-pro",
            "qwen/qwen3-coder",
        ],
        _ => &[],
    }
}

/// Whether an upstream model ID is a usable chat/agent model (as opposed to embeddings,
/// audio/speech, image/video generation, moderation, or legacy completion models).
pub fn is_usable_chat_model(_provider: &str, id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return false;
    }
    let m = trimmed.to_ascii_lowercase();
    let skip_substrings = [
        "embed",
        "whisper",
        "tts",
        "transcribe",
        "transcription",
        "realtime",
        "audio",
        "speech",
        "dall-e",
        "imagen",
        "veo-",
        "grok-2-image",
        "grok-imagine",
        "-image",
        "image-gen",
        "moderation",
        "safeguard",
        "prompt-guard",
        "llama-guard",
        "babbage",
        "davinci",
        "curie",
        "ada-",
        "text-search",
        "text-similarity",
        "code-search",
        "sora",
        "lyria",
        ":free",
    ];
    if skip_substrings.iter().any(|s| m.contains(s)) {
        return false;
    }
    if m.starts_with("ft:") || m.starts_with("text-") || m == "ada" {
        return false;
    }
    true
}

/// Raw non-chat variants some providers list beside the chat model, such as
/// `claude-sonnet-5.5:batch`, `deepseek-v4.1-flash-1214:tee` or `grok-4.7:batch`.
pub fn is_non_chat_variant(id: &str) -> bool {
    id.split(':')
        .skip(1)
        .any(|seg| matches!(seg.trim().to_ascii_lowercase().as_str(), "batch" | "tee"))
}

/// Whether a model id names an older version or a dated snapshot, so apps can tuck it behind
/// search or an "Older models" group. Dated: an 8-digit `YYYYMMDD` or 4-digit `MMDD` segment.
/// Older: a version family before the current flagship line of its maker.
pub fn is_legacy_model(id: &str) -> bool {
    let m = id.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m).to_string();
    let parts: Vec<&str> = m.split(['-', '_', '@', '.']).collect();
    if parts.iter().any(|p| {
        (p.len() == 8 || p.len() == 4)
            && p.chars().all(|c| c.is_ascii_digit())
            && !p.starts_with('0')
    }) {
        return true;
    }
    // Version right after the family name, e.g. `claude-opus-4-8` -> 4.8, `gpt-5.2` -> 5.2.
    let version_after = |family_idx: usize| -> Option<f64> {
        let mut nums: Vec<&str> = Vec::new();
        for p in parts.iter().skip(family_idx + 1) {
            if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) {
                nums.push(p);
            } else {
                break;
            }
        }
        if nums.is_empty() {
            return None;
        }
        let joined = if nums.len() > 1 && nums[0].len() == 1 {
            format!("{}.{}", nums[0], nums[1])
        } else {
            nums[0].to_string()
        };
        joined.parse().ok()
    };
    if m.starts_with("claude-") {
        for (i, p) in parts.iter().enumerate() {
            if matches!(*p, "opus" | "sonnet" | "haiku" | "fable") {
                return version_after(i).is_some_and(|v| v < 5.0);
            }
        }
        return false;
    }
    if m.starts_with("gpt-") {
        return version_after(0).is_some_and(|v| v < 5.0);
    }
    if m.starts_with("grok-") {
        return version_after(0).is_some_and(|v| v < 4.5);
    }
    if m.starts_with("gemini-") {
        return version_after(0).is_some_and(|v| v < 3.0);
    }
    false
}

fn is_preferred_curated_model(provider: &str, id: &str) -> bool {
    let m = id.to_ascii_lowercase();
    match provider {
        "anthropic" => m.starts_with("claude-"),
        "openai" => {
            m.starts_with("gpt-5")
                || m.starts_with("gpt-4.1")
                || m.starts_with("gpt-4o")
                || m.starts_with("o3")
                || m.starts_with("o4")
                || m.starts_with("o1")
        }
        "xai" => m.starts_with("grok-4") || m.starts_with("grok-3") || m.starts_with("grok-code"),
        "gemini" => {
            m.starts_with("gemini-2.5") || m.starts_with("gemini-2.0") || m.starts_with("gemini-3")
        }
        "groq" => {
            m.contains("llama-3.3")
                || m.contains("qwen")
                || m.contains("gpt-oss")
                || m.contains("deepseek")
                || m.contains("kimi")
        }
        "openrouter" => {
            m.starts_with("anthropic/claude-")
                || m.starts_with("openai/gpt-5")
                || m.starts_with("openai/o3")
                || m.starts_with("openai/o4")
                || m.starts_with("x-ai/grok-4")
                || m.starts_with("google/gemini-2.5")
                || m.starts_with("qwen/qwen3")
                || m.starts_with("deepseek/deepseek-")
        }
        _ => true,
    }
}

/// Curate usable chat/agent models for an active egress provider.
/// - When `upstream_ids` is `Some`, filters out non-chat models and deduplicates.
///   Small catalogs (<= 25 usable models) are kept in full; large catalogs prioritize
///   curated/flagship models and cap at 20 entries so UI pickers stay clean.
/// - When `upstream_ids` is `None` or yields no usable models, falls back to
///   `fallback_provider_models(provider)`.
pub fn curated_provider_models(provider: &str, upstream_ids: Option<&[String]>) -> Vec<String> {
    const SMALL_CATALOG_LIMIT: usize = 25;
    const LARGE_CATALOG_CAP: usize = 20;

    let mut usable: Vec<String> = Vec::new();
    if let Some(ids) = upstream_ids {
        for raw in ids {
            let id = raw.trim();
            if is_usable_chat_model(provider, id)
                && !is_non_chat_variant(id)
                && !usable.iter().any(|x| x == id)
            {
                usable.push(id.to_string());
            }
        }
    }
    if usable.is_empty() {
        return fallback_provider_models(provider)
            .iter()
            .map(|s| (*s).to_string())
            .collect();
    }
    if usable.len() <= SMALL_CATALOG_LIMIT {
        return usable;
    }
    let mut out: Vec<String> = Vec::new();
    for id in &usable {
        if is_preferred_curated_model(provider, id) {
            out.push(id.clone());
            if out.len() >= LARGE_CATALOG_CAP {
                return out;
            }
        }
    }
    for id in usable {
        if !out.contains(&id) {
            out.push(id);
            if out.len() >= LARGE_CATALOG_CAP {
                break;
            }
        }
    }
    out
}

/// Structured error for `GET /v1/egress/{provider}/v1/models`: distinguishes explicit
/// policy denials (`403 egress_denied`, where we must NOT synthesize `available: true`
/// fallback models) from transient/upstream errors (such as `502` or `404`).
#[derive(Debug, Clone)]
pub enum EgressModelsError {
    Denied(String),
    Other(String),
}

impl EgressModelsError {
    pub fn message(&self) -> &str {
        match self {
            Self::Denied(m) | Self::Other(m) => m,
        }
    }
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Denied(_))
    }
}

/// `GET /v1/egress/{provider}/v1/models` through exeat: the provider's model list, as is.
pub async fn egress_models(provider: &str) -> Result<Value, EgressModelsError> {
    let client = crate::exeat::Client::from_env()
        .ok_or_else(|| EgressModelsError::Other("no HOME and no EXEAT_SOCKET".into()))?;
    let mut s = client
        .stream(
            "GET",
            &format!("/v1/egress/{provider}/v1/models"),
            &egress_headers(provider),
            &json!({}),
        )
        .await
        .map_err(EgressModelsError::Other)?;
    let status = s.status;
    let retry = s.retry_after.take();
    let text = s.text().await;
    if !(200..300).contains(&status) {
        let err = egress_error(status, &text, retry);
        if matches!(err, ModelError::EgressDenied { .. }) || status == 403 {
            return Err(EgressModelsError::Denied(err.to_string()));
        }
        return Err(EgressModelsError::Other(err.to_string()));
    }
    serde_json::from_str(&text)
        .map_err(|e| EgressModelsError::Other(format!("bad model list: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_models_filter_non_chat_and_fallback() {
        assert!(is_usable_chat_model("openai", "gpt-5.2"));
        assert!(!is_usable_chat_model("openai", "text-embedding-3-large"));
        assert!(!is_usable_chat_model("openai", "whisper-1"));
        assert!(!is_usable_chat_model("openai", "dall-e-3"));
        assert!(!is_usable_chat_model("openai", "tts-1-hd"));
        assert!(!is_usable_chat_model("openai", "omni-moderation-latest"));
        assert!(!is_usable_chat_model("xai", "grok-2-image-1212"));

        // Small catalog keeps all usable models and strips non-chat ones.
        let small = vec![
            "gpt-5.2".into(),
            "text-embedding-3-small".into(),
            "gpt-5.2".into(),
            "o4-mini".into(),
            "whisper-1".into(),
        ];
        assert_eq!(
            curated_provider_models("openai", Some(&small)),
            vec!["gpt-5.2".to_string(), "o4-mini".to_string()]
        );

        // Large catalog (>25) prioritizes curated models and caps at 20.
        let mut large: Vec<String> = (0..30).map(|i| format!("misc-model-{i}")).collect();
        large.push("gpt-5.2".into());
        large.push("o3".into());
        let curated = curated_provider_models("openai", Some(&large));
        assert_eq!(curated.len(), 20);
        assert_eq!(curated[0], "gpt-5.2");
        assert_eq!(curated[1], "o3");

        // Missing or empty upstream falls back to built-in curated list.
        assert!(!curated_provider_models("gemini", None).is_empty());
        assert!(!curated_provider_models("anthropic", Some(&[])).is_empty());
    }

    #[test]
    fn egress_headers_cover_all_providers_with_placeholders() {
        let h = egress_headers("groq");
        assert!(h
            .iter()
            .any(|(k, v)| *k == "Authorization" && v == "Bearer exeat-egress-groq-placeholder"));
        let h = egress_headers("openrouter");
        assert!(h.iter().any(
            |(k, v)| *k == "Authorization" && v == "Bearer exeat-egress-openrouter-placeholder"
        ));
        let h = egress_headers("anthropic");
        assert!(h
            .iter()
            .any(|(k, v)| *k == "x-api-key" && v == "exeat-egress-anthropic-placeholder"));
    }

    #[test]
    fn anthropic_adapter_shapes_system_tools_and_results() {
        let msgs = vec![
            json!({"role":"system","content":"be brief"}),
            json!({"role":"user","content":"hi"}),
            json!({"role":"assistant","content":"","tool_calls":[{"id":"tc_1","type":"function","function":{"name":"musterbook__memory__search","arguments":"{\"query\":\"surf\"}"}}]}),
            json!({"role":"tool","tool_call_id":"tc_1","content":"found"}),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"musterbook__memory__search","description":"d","parameters":{"type":"object"}}}),
        ];
        let b = to_anthropic("claude-x", &msgs, &tools);
        assert_eq!(b["system"], "be brief");
        assert_eq!(
            b["messages"][0],
            json!({"role":"user","content":[{"type":"text","text":"hi"}]})
        );
        assert_eq!(
            b["messages"][1]["content"][0],
            json!({"type":"tool_use","id":"tc_1","name":"musterbook__memory__search","input":{"query":"surf"}})
        );
        assert_eq!(
            b["messages"][2]["content"][0],
            json!({"type":"tool_result","tool_use_id":"tc_1","content":"found"})
        );
        assert_eq!(b["tools"][0]["input_schema"], json!({"type":"object"}));
        assert_eq!(b["stream"], true);
        assert!(b["max_tokens"].as_u64().unwrap() > 0);
    }

    #[test]
    fn anthropic_adapter_turns_pictures_into_image_blocks() {
        let msgs = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "What is this?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
        ]})];
        let b = to_anthropic("claude-x", &msgs, &[]);
        assert_eq!(
            b["messages"][0]["content"],
            json!([
                {"type": "text", "text": "What is this?"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
            ])
        );
    }

    #[test]
    fn anthropic_cache_tokens_count_as_input_like_exeat() {
        let mut out = Outcome::new();
        let mut blocks = std::collections::HashMap::new();
        let ev = json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "cache_creation_input_tokens": 3, "cache_read_input_tokens": 5, "output_tokens": 1}}});
        apply_anthropic(&ev, &mut out, &mut blocks, &mut |_| {}).unwrap();
        assert_eq!(out.input_tokens, 18);
    }

    #[test]
    fn egress_errors_are_classified() {
        let d = egress_error(
            403,
            r#"{"error":{"type":"egress_denied","code":"model_not_allowed","message":"no"}}"#,
            None,
        );
        assert!(matches!(&d, ModelError::EgressDenied { code, .. } if code == "model_not_allowed"));
        assert_eq!(
            d.reason().as_deref(),
            Some("egress_denied:model_not_allowed")
        );
        let c = egress_error(
            429,
            r#"{"error":{"type":"egress_cap_exceeded","code":"daily_cost","limit":5,"used":5.2,"resets_at":"2026-12-12T08:00:00Z"}}"#,
            Some("3600".into()),
        );
        assert!(c.to_string().contains("2026-12-12T08:00:00Z"), "{c}");
        let u = egress_error(
            429,
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
            None,
        );
        assert!(
            matches!(u, ModelError::Status(429, _)),
            "upstream errors pass through"
        );
    }

    #[test]
    fn openrouter_usage_cost_populates_outcome_cost_usd() {
        let mut out = Outcome::new();
        let text_chunk = json!({
            "choices": [{"index": 0, "delta": {"content": "hello"}, "finish_reason": null}]
        });
        apply_chunk(&text_chunk, &mut out, &mut |_| {}, false).unwrap();
        assert_eq!(out.cost_usd, None);

        let usage_chunk = json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 350,
                "total_tokens": 1550,
                "cost": 0.00425
            }
        });
        apply_chunk(&usage_chunk, &mut out, &mut |_| {}, false).unwrap();
        assert_eq!(out.input_tokens, 1200);
        assert_eq!(out.output_tokens, 350);
        assert!(!out.estimated);
        assert_eq!(out.cost_usd, Some(0.00425));

        // Negative cost is ignored and does not overwrite valid cost.
        let bad_chunk = json!({
            "choices": [],
            "usage": {"cost": -1.5}
        });
        apply_chunk(&bad_chunk, &mut out, &mut |_| {}, false).unwrap();
        assert_eq!(out.cost_usd, Some(0.00425));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn empty() -> Outcome {
        Outcome::new()
    }

    /// What the person sees, what streamed, and the thinking, for an answer in these pieces.
    fn split(pieces: &[&str]) -> (String, String, String) {
        let mut out = empty();
        let mut streamed = String::new();
        for p in pieces {
            let v = json!({"choices": [{"delta": {"content": p}}]});
            apply_chunk(&v, &mut out, &mut |d| streamed.push_str(d), false).unwrap();
        }
        out.answered(&mut |d| streamed.push_str(d));
        (out.content, streamed, out.thoughts)
    }

    #[test]
    fn thinking_in_the_text_never_becomes_the_reply() {
        for pieces in [
            vec!["<think>It's blue.</think>\n\nBecause of the air."],
            vec![
                "<thi",
                "nk>It's",
                " blue.</th",
                "ink>\n",
                "\nBecause",
                " of the air.",
            ],
            vec!["\n<thinking>It's blue.</thinking>Because of the air."],
        ] {
            let (content, streamed, thoughts) = split(&pieces);
            assert_eq!(content, "Because of the air.", "{pieces:?}");
            assert_eq!(streamed, content);
            assert_eq!(thoughts, "It's blue.");
        }
        // No opening tag: it streams, and the finished reply is without it.
        let (content, _, thoughts) = split(&["It's blue.\n</think>\n", "Because of the air."]);
        assert_eq!(content, "Because of the air.");
        assert_eq!(thoughts, "It's blue.");
    }

    #[test]
    fn a_reply_about_the_tag_keeps_it_and_no_reply_is_ever_empty() {
        let about = "Models write <think>like this</think> sometimes.";
        assert_eq!(split(&[about]).0, about);
        assert_eq!(split(&["<", "b>bold</b>"]).0, "<b>bold</b>");
        assert_eq!(split(&["  ", "hi"]).0, "  hi");
        let (content, streamed, thoughts) = split(&["<think>Only ", "this"]);
        assert_eq!(
            (content.as_str(), streamed.as_str()),
            ("Only this", "Only this")
        );
        assert_eq!(thoughts, "");
    }

    #[test]
    fn thinking_sent_beside_the_answer_is_kept_apart() {
        let mut out = empty();
        for delta in [
            json!({"reasoning": "Hm. ", "reasoning_details": [{"text": "Hm. "}]}),
            json!({"reasoning_content": "Right."}),
            json!({"reasoning_details": [{"type": "reasoning.summary", "summary": " Yes."}]}),
            json!({"content": "Blue."}),
        ] {
            let v = json!({"choices": [{"delta": delta}]});
            apply_chunk(&v, &mut out, &mut |_| {}, false).unwrap();
        }
        assert_eq!(out.thoughts, "Hm. Right. Yes.");
        assert_eq!(out.content, "Blue.");
        let mut out = empty();
        for d in [
            json!({"type": "thinking_delta", "thinking": "Hm."}),
            json!({"type": "signature_delta", "signature": "x"}),
            json!({"type": "text_delta", "text": "Blue."}),
        ] {
            let v = json!({"type": "content_block_delta", "index": 0, "delta": d});
            apply_anthropic(&v, &mut out, &mut Default::default(), &mut |_| {}).unwrap();
        }
        assert_eq!(
            (out.thoughts.as_str(), out.content.as_str()),
            ("Hm.", "Blue.")
        );
    }

    fn chunk(index: u64) -> Value {
        json!({"choices": [{"delta": {"tool_calls": [{"index": index, "function": {"name": "t", "arguments": "{}"}}]}}]})
    }

    #[test]
    fn a_streamed_tool_call_index_is_capped() {
        let mut out = empty();
        apply_chunk(&chunk(2), &mut out, &mut |_| {}, false).unwrap();
        assert_eq!(out.tool_calls.len(), 3);
        apply_chunk(
            &chunk((MAX_TOOL_CALLS - 1) as u64),
            &mut out,
            &mut |_| {},
            false,
        )
        .unwrap();
        assert_eq!(out.tool_calls.len(), MAX_TOOL_CALLS);
        for huge in [MAX_TOOL_CALLS as u64, 4_000_000_000, u64::MAX] {
            let mut out = empty();
            let e = apply_chunk(&chunk(huge), &mut out, &mut |_| {}, false).unwrap_err();
            assert!(e.to_string().contains("out of range"), "{e}");
            assert!(
                out.tool_calls.is_empty(),
                "nothing was allocated for {huge}"
            );
        }
    }

    #[test]
    fn non_chat_variants_and_legacy_models_are_recognized() {
        assert!(is_non_chat_variant("claude-sonnet-5.5:batch"));
        assert!(is_non_chat_variant("deepseek/deepseek-v4.1-flash-1214:tee"));
        assert!(is_non_chat_variant("grok-4.7:batch"));
        assert!(!is_non_chat_variant("qwen3:14b"));
        assert!(!is_non_chat_variant("gpt-5.2"));
        // Listing hides them, but an explicit choice of one is still a usable selection.
        let ids: Vec<String> = vec![
            "claude-sonnet-5.5".into(),
            "claude-sonnet-5.5:batch".into(),
            "claude-opus-5-5:tee".into(),
        ];
        assert_eq!(
            curated_provider_models("anthropic", Some(&ids)),
            vec!["claude-sonnet-5.5".to_string()]
        );
        assert!(is_usable_chat_model("anthropic", "claude-sonnet-5.5:batch"));

        for old in [
            "claude-opus-4-5-20251101",
            "claude-sonnet-4.5",
            "anthropic/claude-haiku-4.5",
            "gpt-4.1",
            "grok-4",
            "grok-3-mini",
            "gemini-2.5-pro",
            "google/gemini-2.0-flash",
        ] {
            assert!(is_legacy_model(old), "{old}");
        }
        for current in [
            "claude-opus-5-5",
            "claude-sonnet-5.5",
            "claude-fable-5-2",
            "gpt-5.2",
            "gpt-6.2-astra",
            "grok-4.7",
            "grok-4.5",
            "gemini-4-neon-high",
            "qwen3-coder",
        ] {
            assert!(!is_legacy_model(current), "{current}");
        }
    }
}
