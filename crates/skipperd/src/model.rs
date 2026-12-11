//! Tide-minimal: stream a chat completion from an OpenAI-compatible `/v1/chat/completions`.
//!
//! No Authorization header is ever sent, the HTTP client has no TLS, and system proxies are
//! ignored, so this module can only reach plain-http loopback endpoints (Ollama, mlx_lm.server,
//! LM Studio). Frontier models wait for exeat egress (ask E1).

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::Resolved;

#[derive(Debug, Clone)]
pub struct Outcome {
    pub content: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated: bool,
    pub ms: u64,
    pub finish_reason: Option<String>,
    /// Native OpenAI-style tool calls, in order. Empty when the model just answered.
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCall {
    /// The function name as the model sent it (`almanac__memory__search`).
    pub name: String,
    /// The arguments as the model sent them: a JSON object as text (may be invalid).
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    /// Could not connect at all; the next fallback alias may work.
    Connect(String),
    Status(u16, String),
    Stream(String),
    Cancelled,
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "cannot reach the model server: {e}"),
            Self::Status(s, b) => write!(f, "model server answered {s}: {b}"),
            Self::Stream(e) => write!(f, "model stream failed: {e}"),
            Self::Cancelled => write!(f, "cancelled"),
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
    mut on_delta: impl FnMut(&str),
) -> Result<Outcome, ModelError> {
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
        let text = skipper_contract::redact_secrets(&text.chars().take(300).collect::<String>());
        return Err(ModelError::Status(status, text));
    }
    let is_json = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));

    let mut out = Outcome {
        content: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        estimated: true,
        ms: 0,
        finish_reason: None,
        tool_calls: Vec::new(),
    };
    if is_json {
        // A server that ignored stream:true.
        let v: Value = resp.json().await.map_err(|e| ModelError::Stream(e.to_string()))?;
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
                Err(_) => return Err(ModelError::Stream(format!("no data for {}s", IDLE.as_secs()))),
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ModelError::Stream(e.to_string())),
                Ok(Some(Ok(c))) => c,
            };
            buf.extend_from_slice(&chunk);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else { continue };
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
    out.tool_calls.retain(|c| !c.name.is_empty());
    if out.estimated {
        let prompt_chars: usize = messages.iter().map(|m| m["content"].as_str().map_or(0, str::len)).sum();
        out.input_tokens = (prompt_chars / 4) as u64;
        out.output_tokens = (out.content.len() / 4) as u64;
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

fn apply_chunk(v: &Value, out: &mut Outcome, on_delta: &mut impl FnMut(&str), whole: bool) -> Result<(), ModelError> {
    if let Some(err) = v.get("error") {
        let msg = err["message"].as_str().map(str::to_string).unwrap_or_else(|| err.to_string());
        return Err(ModelError::Stream(skipper_contract::redact_secrets(&msg)));
    }
    if let Some(choice) = v["choices"].get(0) {
        let piece = if whole { &choice["message"]["content"] } else { &choice["delta"]["content"] };
        if let Some(s) = piece.as_str() {
            if !s.is_empty() {
                out.content.push_str(s);
                on_delta(s);
            }
        }
        let calls = if whole { &choice["message"]["tool_calls"] } else { &choice["delta"]["tool_calls"] };
        for (n, c) in calls.as_array().into_iter().flatten().enumerate() {
            // Streamed calls arrive in fragments keyed by `index`; a whole message lists them.
            let i = if whole { n } else { c["index"].as_u64().unwrap_or(n as u64) as usize };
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
    }
    Ok(())
}
