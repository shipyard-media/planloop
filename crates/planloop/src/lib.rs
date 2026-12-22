//! A small blocking client for planloopd's Unix socket: JSON requests and the SSE stream.
//! No HTTP library: one request per connection, `Connection: close`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use serde_json::{json, Value};

pub struct Client {
    pub socket: PathBuf,
}

/// The default socket, resolved like planloopd does (`PLANLOOP_SOCKET`, then the OS default).
pub fn default_socket() -> PathBuf {
    planloop_contract::paths::Paths::from_env().socket
}

/// Reads an HTTP/1.1 chunked body as a plain byte stream.
struct Chunked<R: BufRead> {
    inner: R,
    left: usize,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = String::new();
            if self.inner.read_line(&mut line)? == 0 {
                self.done = true;
                return Ok(0);
            }
            if line.trim().is_empty() {
                // CRLF after the previous chunk's data
                line.clear();
                if self.inner.read_line(&mut line)? == 0 {
                    self.done = true;
                    return Ok(0);
                }
            }
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|e| std::io::Error::other(format!("bad chunk size: {e}")))?;
            if size == 0 {
                self.done = true;
                return Ok(0);
            }
            self.left = size;
        }
        let max = buf.len().min(self.left);
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 {
            self.done = true;
        }
        self.left -= n;
        Ok(n)
    }
}

struct Head {
    status: u16,
    chunked: bool,
    length: Option<usize>,
}

fn read_head(r: &mut impl BufRead) -> Result<Head, String> {
    let mut line = String::new();
    r.read_line(&mut line).map_err(|e| e.to_string())?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad response from planloopd: {line:?}"))?;
    let mut head = Head {
        status,
        chunked: false,
        length: None,
    };
    loop {
        line.clear();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("transfer-encoding:") {
            head.chunked = v.contains("chunked");
        } else if let Some(v) = lower.strip_prefix("content-length:") {
            head.length = v.trim().parse().ok();
        }
    }
    Ok(head)
}

/// Server-sent events from `GET /v1/events`.
pub struct Events {
    reader: Box<dyn BufRead + Send>,
}

impl Iterator for Events {
    type Item = Result<Value, String>;
    fn next(&mut self) -> Option<Self::Item> {
        let mut data = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None,
                Err(e) => return Some(Err(e.to_string())),
                Ok(_) => {}
            }
            let l = line.trim_end_matches(['\r', '\n']);
            if l.is_empty() {
                if data.is_empty() {
                    continue;
                }
                return Some(serde_json::from_str(&data).map_err(|e| format!("bad event: {e}")));
            }
            if let Some(d) = l.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
            }
            // comments (`: keepalive`, `: connected`) and other fields are ignored
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatResult {
    pub conv: String,
    pub run: String,
    pub plan: String,
    pub state: String,
    pub content: String,
    pub error: Option<String>,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    fn connect(&self) -> Result<UnixStream, String> {
        UnixStream::connect(&self.socket).map_err(|e| {
            format!(
                "cannot connect to planloopd at {} ({e}). Is planloopd running?",
                self.socket.display()
            )
        })
    }

    /// One JSON request. Returns the status and the JSON body (non-2xx bodies are `{"error":…}`).
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), String> {
        let mut s = self.connect()?;
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nAccept: application/json\r\n");
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        // A server may answer (404, 400) and close before it has read the whole body. That is a
        // finished exchange, not a failed write: ignore EPIPE/ECONNRESET and read the answer.
        if let Err(e) = s
            .write_all(req.as_bytes())
            .and_then(|_| s.write_all(payload.as_bytes()))
        {
            if !matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) {
                return Err(e.to_string());
            }
        }
        let mut r = BufReader::new(s);
        let head = read_head(&mut r)?;
        let mut bytes = Vec::new();
        if head.chunked {
            Chunked {
                inner: r,
                left: 0,
                done: false,
            }
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        } else if let Some(n) = head.length {
            bytes.resize(n, 0);
            r.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        } else {
            r.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        }
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(|e| format!("bad JSON from planloopd: {e}"))?
        };
        Ok((head.status, v))
    }

    /// `request`, but a non-2xx becomes `Err(error message)`.
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let (status, v) = self.request(method, path, body)?;
        if (200..300).contains(&status) {
            Ok(v)
        } else {
            Err(v["error"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("planloopd answered {status}")))
        }
    }

    /// Subscribe to `GET /v1/events?<query>`. Returns once the server confirms the subscription.
    pub fn events(&self, query: &str) -> Result<Events, String> {
        let mut s = self.connect()?;
        let path = if query.is_empty() {
            "/v1/events".to_string()
        } else {
            format!("/v1/events?{query}")
        };
        let req = format!("GET {path} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nAccept: text/event-stream\r\n\r\n");
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut r = BufReader::new(s);
        let head = read_head(&mut r)?;
        if head.status != 200 {
            return Err(format!("events: planloopd answered {}", head.status));
        }
        let mut reader: Box<dyn BufRead + Send> = if head.chunked {
            Box::new(BufReader::new(Chunked {
                inner: r,
                left: 0,
                done: false,
            }))
        } else {
            Box::new(r)
        };
        // Wait for the `: connected` comment so nothing posted after this call is missed.
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                return Err("events stream closed before it started".into());
            }
            if line.starts_with(": connected") || line.starts_with(":connected") {
                break;
            }
        }
        Ok(Events { reader })
    }

    pub fn create_conversation(&self) -> Result<String, String> {
        self.create_conversation_in(None)
    }

    /// A new conversation that works in `project`, one of the configured project folders,
    /// instead of an empty folder of its own (`None`).
    pub fn create_conversation_in(&self, project: Option<&str>) -> Result<String, String> {
        let body = match project {
            Some(p) => json!({"project": p}),
            None => json!({}),
        };
        let v = self.call("POST", "/v1/conversations", Some(&body))?;
        v["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "no id in response".into())
    }

    /// Send one message and stream the reply. `on_token` gets each fragment as it arrives.
    pub fn chat(
        &self,
        conv: Option<&str>,
        alias: Option<&str>,
        content: &str,
        on_token: impl FnMut(&str),
    ) -> Result<ChatResult, String> {
        self.chat_with_events(conv, alias, content, on_token, |_| {})
    }

    /// Like `chat`, and `on_event` also sees this run's `tool`, `approval` (questions included)
    /// and `notify` events, so a terminal can say what is running and what is waiting for the
    /// person.
    pub fn chat_with_events(
        &self,
        conv: Option<&str>,
        alias: Option<&str>,
        content: &str,
        on_token: impl FnMut(&str),
        on_event: impl FnMut(&Value),
    ) -> Result<ChatResult, String> {
        self.chat_with_toolsets(conv, alias, None, content, on_token, on_event)
    }

    /// Like `chat_with_events`, for a run limited to the named tool sets (`None`: config's
    /// default sets, or every tool).
    pub fn chat_with_toolsets(
        &self,
        conv: Option<&str>,
        alias: Option<&str>,
        toolsets: Option<&[String]>,
        content: &str,
        on_token: impl FnMut(&str),
        on_event: impl FnMut(&Value),
    ) -> Result<ChatResult, String> {
        self.chat_with_options(conv, alias, toolsets, None, content, on_token, on_event)
    }

    /// Like `chat_with_toolsets`, with an optional `workflow` override (`"auto"`, `"code"`, or `"chat"`).
    #[allow(clippy::too_many_arguments)]
    pub fn chat_with_options(
        &self,
        conv: Option<&str>,
        alias: Option<&str>,
        toolsets: Option<&[String]>,
        workflow: Option<&str>,
        content: &str,
        mut on_token: impl FnMut(&str),
        mut on_event: impl FnMut(&Value),
    ) -> Result<ChatResult, String> {
        let conv = match conv {
            Some(c) => c.to_string(),
            None => self.create_conversation()?,
        };
        let events = self.events(&format!("conv={conv}"))?;
        let mut body = json!({"content": content});
        if let Some(a) = alias {
            body["alias"] = json!(a);
        }
        if let Some(t) = toolsets {
            body["toolsets"] = json!(t);
        }
        if let Some(w) = workflow {
            body["workflow"] = json!(w);
        }
        let started = self.call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&body),
        )?;
        let run = started["run"].as_str().unwrap_or_default().to_string();
        let mut plan = started["plan"].as_str().unwrap_or_default().to_string();
        let mut content_out = String::new();
        for ev in events {
            let ev = ev?;
            if ev["run"] != json!(run) && ev["run"]["id"] != json!(run) {
                continue;
            }
            match ev["type"].as_str() {
                Some("message") => {
                    if ev["role"] == "user" {
                        continue;
                    }
                    if let Some(d) = ev["delta"].as_str() {
                        content_out.push_str(d);
                        on_token(d);
                    } else if let Some(c) = ev["content"].as_str() {
                        content_out = c.to_string(); // final, redacted copy as written to the trace
                    }
                }
                Some("tool")
                | Some("approval")
                | Some("notify")
                | Some("context.compacted")
                | Some("workflow.start")
                | Some("workflow.stage")
                | Some("workflow.verify")
                | Some("workflow.review")
                | Some("workflow.end") => on_event(&ev),
                Some("run") => {
                    if let Some(p) = ev["run"]["plan"].as_str().filter(|p| !p.is_empty()) {
                        plan = p.to_string();
                    }
                    let state = ev["run"]["state"].as_str().unwrap_or("").to_string();
                    if state != "running" && state != "queued" && state != "cancelling" {
                        return Ok(ChatResult {
                            conv,
                            run,
                            plan,
                            state,
                            content: content_out,
                            error: ev["run"]["error"].as_str().map(str::to_string),
                        });
                    }
                }
                _ => {}
            }
        }
        Err("event stream ended before the run finished".into())
    }
}
