//! The conversation inspector: `GET /v1/conversations/{id}/assets` (uploads, files the agent
//! sent or showed, project files its tools wrote, and the links in what everyone said) and
//! the `assets.updated` event. A scripted OpenAI-compatible model on 127.0.0.1 answers, and
//! a small MCP server (`web`) fetches a page with links and writes project files.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// FNV-1a, as planloopd derives path-based asset ids.
fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

const JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1, 2, 3,
];
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
const PDF: &[u8] = b"%PDF-1.4\n%fake\n";

#[derive(Clone, Default)]
struct Script {
    turns: Arc<Mutex<VecDeque<Value>>>,
}

fn data(v: Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {v}\n\n")))
}

/// Each turn is `{"text": …}` or `{"call": name, "args": {...}}`; then "Done.".
async fn completions(State(s): State<Script>, _body: Bytes) -> Response {
    let turn = s
        .turns
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(json!({"text": "Done."}));
    let mut chunks = Vec::new();
    let finish = if let Some(name) = turn["call"].as_str() {
        chunks.push(data(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":name,"arguments":turn["args"].to_string()}}]}}]})));
        "tool_calls"
    } else {
        chunks.push(data(
            json!({"choices":[{"index":0,"delta":{"content":turn["text"]}}]}),
        ));
        "stop"
    };
    chunks.push(data(
        json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
    ));
    chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

/// `web.fetch` (read-only) answers with links; `web.write` writes `path` under the project
/// folder given as $1.
const WEB_MCP: &str = r#"#!/bin/sh
proj="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\),"method".*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"0"}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"fetch","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"write","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":false}}]}}\n' "$id" ;;
    *'"tools/call"'*)
      case "$line" in
        *'"name":"fetch"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"Found [Rust site](https://www.rust-lang.org/learn) and https://crates.io/crates/serde."}],"isError":false}}\n' "$id" ;;
        *'"name":"write"'*)
          p=$(printf '%s' "$line" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
          mkdir -p "$(dirname "$proj/$p")"
          printf 'summary\n' > "$proj/$p"
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"wrote %s"}],"isError":false}}\n' "$id" "$p" ;;
      esac ;;
  esac
done
"#;

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    project: PathBuf,
    script: Script,
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("home");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    std::fs::write(project.join("report.pdf"), PDF).unwrap();
    std::fs::write(project.join("chart.png"), PNG).unwrap();
    let script = Script::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://127.0.0.1:{port}/v1");
    let mcp = root.join("web-mcp.sh");
    std::fs::write(&mcp, WEB_MCP).unwrap();
    std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "schema: 1\nmodels:\n  default: local/text\n  aliases:\n    local/text: {{ base_url: \"{base}\", model: \"mock-coder\" }}\nexeat:\n  projects: [\"{p}\"]\ntools:\n  plan_steps: false\n  mcp_servers:\n    web: {{ command: \"{m}\", args: [\"{p}\"], trust: host }}\nconversations:\n  auto_title: false\n",
            p = project.display(),
            m = mcp.display(),
        ),
    )
    .unwrap();
    let paths = Paths::under(&root);
    let socket = paths.socket.clone();
    let (tx, rx) = oneshot::channel::<()>();
    no_real_exeat();
    let handle = tokio::spawn(serve(ServeOptions { paths, home: None }, async move {
        let _ = rx.await;
    }));
    for _ in 0..2400 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Setup {
        _dir: dir,
        root,
        project,
        script,
        socket,
        stop: tx,
        handle,
    }
}

impl Setup {
    fn turns(&self, turns: Vec<Value>) {
        self.script.turns.lock().unwrap().extend(turns);
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(10), self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// `POST …/attachments?name=…` with a byte body.
fn upload(socket: &Path, conv: &str, name: &str, ctype: &str, body: &[u8]) -> Value {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let head = format!(
        "POST /v1/conversations/{conv}/attachments?name={name} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    assert!(
        out.starts_with(b"HTTP/1.1 201"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    serde_json::from_slice(&out[split + 4..]).unwrap()
}

/// `GET path` with the raw body bytes (for downloads).
fn download(socket: &Path, path: &str) -> (u16, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let head = format!("GET {path} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\n\r\n");
    s.write_all(head.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert!(!head.to_ascii_lowercase().contains("chunked"), "{head}");
    (status, out[split + 4..].to_vec())
}

/// Posts a message and waits for its run to end.
fn send(c: &Client, conv: &str, body: Value) -> Value {
    let started = c
        .call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&body),
        )
        .unwrap();
    let run = started["run"].as_str().unwrap().to_string();
    for _ in 0..400 {
        let r = c.call("GET", &format!("/v1/runs/{run}"), None).unwrap();
        if r["state"] != "running" {
            return r;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("run {run} did not end");
}

/// Every `assets.updated` event of `conv`, as they arrive.
fn watch(sock: PathBuf, conv: String) -> Arc<Mutex<Vec<Value>>> {
    let got = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let out = got.clone();
    std::thread::spawn(move || {
        let events = Client::new(sock).events(&format!("conv={conv}")).unwrap();
        tx.send(()).unwrap();
        for ev in events {
            let Ok(ev) = ev else { return };
            if ev["type"] == "assets.updated" {
                out.lock().unwrap().push(ev);
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    got
}

fn assets(sock: &Path, conv: &str, query: &str) -> (u16, Value) {
    let path = if query.is_empty() {
        format!("/v1/conversations/{conv}/assets")
    } else {
        format!("/v1/conversations/{conv}/assets?{query}")
    };
    Client::new(sock).request("GET", &path, None).unwrap()
}

fn names(v: &Value) -> Vec<String> {
    v["media_and_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap().to_string())
        .collect()
}

fn urls(v: &Value) -> Vec<String> {
    v["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["url"].as_str().unwrap().to_string())
        .collect()
}

fn by_name<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["media_and_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {v:#}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_inspector_lists_files_and_links_newest_first_and_announces_new_ones() {
    let s = setup().await;
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    // These turns work in the configured project folder (the mock MCP server writes there),
    // attached on purpose; new conversations otherwise get a folder of their own (#104).
    let project = s.project.display().to_string();
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let live = blocking(move || watch(sock2, conv2)).await;

    // An empty conversation has nothing yet.
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (status, empty) = blocking(move || assets(&sock2, &conv2, "")).await;
    assert_eq!(status, 200);
    assert_eq!(
        empty,
        json!({"conversation_id": conv, "media_and_files": [], "links": []})
    );

    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (photo, spec, notes) = blocking(move || {
        (
            upload(&sock2, &conv2, "photo.jpg", "image/jpeg", JPEG),
            upload(&sock2, &conv2, "spec.pdf", "application/pdf", PDF),
            upload(&sock2, &conv2, "notes.txt", "text/plain", b"Buy milk\n"),
        )
    })
    .await;

    s.turns(vec![
        json!({"call": "web__fetch", "args": {"url": "https://www.rust-lang.org"}}),
        json!({"call": "web__write", "args": {"path": "out/summary.md"}}),
        json!({"call": "user__send_file", "args": {"path": "report.pdf", "caption": "Report, see https://docs.example.org/report."}}),
        json!({"text": "Done! See [GitHub](https://GitHub.com/rust-lang/rust#readme) and https://www.rust-lang.org/learn, plus [local](file:///tmp/x.txt)."}),
    ]);
    let ids = json!([photo["id"], spec["id"], notes["id"]]);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run1 = blocking(move || {
        send(
            &c,
            &conv2,
            json!({"content": "Look at [the spec](https://Example.com/spec#intro) and https://github.com/rust-lang/rust. Not file:///Users/me/secret.txt but (https://en.wikipedia.org/wiki/Rust_(programming_language)).", "attachments": ids}),
        )
    })
    .await;
    assert_eq!(run1["state"], "success", "{run1}");
    let run1 = run1["id"].as_str().unwrap().to_string();

    s.turns(vec![
        json!({"call": "user__show", "args": {"path": "chart.png", "title": "Chart"}}),
        json!({"call": "web__write", "args": {"path": "out/summary.md"}}),
        json!({"text": "Ok."}),
    ]);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run2 = blocking(move || {
        send(
            &c,
            &conv2,
            json!({"content": "Again https://github.com/rust-lang/rust"}),
        )
    })
    .await;
    assert_eq!(run2["state"], "success", "{run2}");
    let run2 = run2["id"].as_str().unwrap().to_string();

    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (status, all) = blocking(move || assets(&sock2, &conv2, "")).await;
    assert_eq!(status, 200, "{all}");
    assert_eq!(all["conversation_id"], json!(conv));

    // Files: newest first; the second write of out/summary.md is the one kept.
    assert_eq!(
        names(&all),
        [
            "summary.md",
            "chart.png",
            "report.pdf",
            "photo.jpg",
            "spec.pdf",
            "notes.txt"
        ],
        "{all:#}"
    );
    let project = s.project.display().to_string();
    let f = by_name(&all, "photo.jpg");
    // File ids follow the project path, so they stay the same across sources.
    assert_eq!(
        f["id"],
        json!(format!(
            "asset_{}",
            fnv(f["relative_path"].as_str().unwrap())
        ))
    );
    assert_ne!(
        f["id"],
        json!(format!("asset_{}", photo["id"].as_str().unwrap()))
    );
    assert_eq!(f["kind"], "image");
    assert_eq!(f["source"], "upload");
    assert_eq!(f["mime_type"], "image/jpeg");
    assert_eq!(f["size_bytes"], json!(JPEG.len()));
    assert_eq!(f["relative_path"], ".kip/uploads/photo.jpg");
    assert_eq!(
        f["absolute_path"],
        json!(format!("{project}/.kip/uploads/photo.jpg"))
    );
    assert_eq!(f["run_id"], json!(run1));
    assert!(f["message_id"].as_str().unwrap().starts_with("msg_"), "{f}");
    assert!(f["created_at"].is_string(), "{f}");
    assert_eq!(
        f["url"],
        json!(format!(
            "/v1/conversations/{conv}/attachments/{}",
            photo["id"].as_str().unwrap()
        ))
    );
    let (sock2, url) = (sock.clone(), f["url"].as_str().unwrap().to_string());
    let (status, bytes) = blocking(move || download(&sock2, &url)).await;
    assert_eq!((status, bytes.as_slice()), (200, JPEG));

    let f = by_name(&all, "spec.pdf");
    assert_eq!(
        (&f["kind"], &f["source"]),
        (&json!("pdf"), &json!("upload"))
    );
    let f = by_name(&all, "notes.txt");
    assert_eq!(
        (&f["kind"], &f["source"]),
        (&json!("file"), &json!("upload"))
    );
    assert_eq!(f["mime_type"], "text/plain");
    // The three uploads came with one message.
    assert_eq!(
        by_name(&all, "photo.jpg")["message_id"],
        by_name(&all, "notes.txt")["message_id"]
    );

    let f = by_name(&all, "report.pdf");
    assert_eq!(
        (&f["kind"], &f["source"]),
        (&json!("pdf"), &json!("generated"))
    );
    assert_eq!(f["relative_path"], "report.pdf");
    assert_eq!(f["absolute_path"], json!(format!("{project}/report.pdf")));
    assert_eq!(f["size_bytes"], json!(PDF.len()));
    let (sock2, url) = (sock.clone(), f["url"].as_str().unwrap().to_string());
    let (status, bytes) = blocking(move || download(&sock2, &url)).await;
    assert_eq!((status, bytes.as_slice()), (200, PDF));

    let f = by_name(&all, "chart.png");
    assert_eq!(
        (&f["kind"], &f["source"]),
        (&json!("image"), &json!("generated"))
    );
    assert_eq!(f["mime_type"], "image/png");
    assert!(f.get("url").is_none(), "no attachment copy: {f}");
    assert_eq!(f["run_id"], json!(run2));

    let f = by_name(&all, "summary.md");
    assert_eq!(
        (&f["kind"], &f["source"]),
        (&json!("file"), &json!("workspace"))
    );
    assert_eq!(f["relative_path"], "out/summary.md");
    assert_eq!(
        f["absolute_path"],
        json!(format!("{project}/out/summary.md"))
    );
    assert_eq!(f["size_bytes"], json!(8));
    assert_eq!(f["mime_type"], "text/markdown");
    assert!(f.get("url").is_none(), "{f}");
    assert_eq!(f["run_id"], json!(run2));
    for f in all["media_and_files"].as_array().unwrap() {
        assert!(f.as_object().unwrap().values().all(|v| !v.is_null()), "{f}");
    }

    // Links: newest first, deduplicated by normalized URL, file:// ignored, trailing
    // punctuation and an unbalanced ")" dropped, balanced parentheses kept.
    assert_eq!(
        urls(&all),
        [
            "https://github.com/rust-lang/rust",
            "https://www.rust-lang.org/learn",
            "https://docs.example.org/report",
            "https://crates.io/crates/serde",
            "https://Example.com/spec#intro",
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        ],
        "{all:#}"
    );
    let links = all["links"].as_array().unwrap();
    // The person said it last; the agent's older markdown title is kept.
    assert_eq!(links[0]["sender"], "user");
    assert_eq!(links[0]["title"], "GitHub");
    assert_eq!(links[0]["domain"], "github.com");
    assert_eq!(links[0]["run_id"], json!(run2));
    // The agent's reply repeated the tool's link; the tool's title is kept.
    assert_eq!(links[1]["sender"], "assistant");
    assert_eq!(links[1]["domain"], "rust-lang.org");
    assert_eq!(links[1]["title"], "Rust site");
    // The caption of the file the agent sent.
    assert_eq!(links[2]["sender"], "assistant");
    assert_eq!(
        links[2]["message_id"],
        by_name(&all, "report.pdf")["message_id"]
    );
    assert_eq!(links[3]["sender"], "tool");
    assert!(links[3].get("title").is_none(), "{}", links[3]);
    assert_eq!(links[4]["sender"], "user");
    assert_eq!(links[4]["title"], "the spec");
    assert_eq!(links[4]["domain"], "example.com");
    assert_eq!(links[5]["domain"], "en.wikipedia.org");
    for l in links {
        assert!(l["id"].as_str().unwrap().starts_with("link_"), "{l}");
        assert!(l.as_object().unwrap().values().all(|v| !v.is_null()), "{l}");
    }

    // Ids are stable between calls.
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (_, again) = blocking(move || assets(&sock2, &conv2, "")).await;
    assert_eq!(again, all);

    // Filters.
    let q = |query: &'static str| {
        let (sock2, conv2) = (sock.clone(), conv.clone());
        blocking(move || assets(&sock2, &conv2, query))
    };
    let (_, v) = q("kind=image").await;
    assert_eq!(names(&v), ["chart.png", "photo.jpg"]);
    assert!(urls(&v).is_empty());
    let (_, v) = q("kind=pdf").await;
    assert_eq!(names(&v), ["report.pdf", "spec.pdf"]);
    let (_, v) = q("kind=file").await;
    assert_eq!(names(&v), ["summary.md", "notes.txt"]);
    let (_, v) = q("kind=link").await;
    assert!(names(&v).is_empty());
    assert_eq!(urls(&v).len(), 6);
    let (_, v) = q("q=RUST").await;
    assert!(names(&v).is_empty(), "{v}");
    assert_eq!(
        urls(&v),
        [
            "https://github.com/rust-lang/rust",
            "https://www.rust-lang.org/learn",
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        ]
    );
    let (_, v) = q("q=pdf").await;
    assert_eq!(names(&v), ["report.pdf", "spec.pdf"]);
    assert!(urls(&v).is_empty());
    let (_, v) = q("kind=file&q=out%2F").await;
    assert_eq!(names(&v), ["summary.md"]);
    let (_, v) = q("kind=link&q=the%20spec").await;
    assert_eq!(urls(&v), ["https://Example.com/spec#intro"]);
    let (status, v) = q("kind=video").await;
    assert_eq!(status, 400, "{v}");
    assert!(v["error"].as_str().unwrap().contains("kind"), "{v}");

    // assets.updated: what each event added, once, in the GET shapes.
    for _ in 0..200 {
        if live.lock().unwrap().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Nothing more arrives: repeats are not announced again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let events = live.lock().unwrap().clone();
    let summary: Vec<(Vec<String>, Vec<String>)> = events
        .iter()
        .map(|e| {
            let f = e["added_media_and_files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["name"].as_str().unwrap().to_string())
                .collect();
            let l = e["added_links"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["url"].as_str().unwrap().to_string())
                .collect();
            (f, l)
        })
        .collect();
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            (
                v(&["photo.jpg", "spec.pdf", "notes.txt"]),
                v(&[
                    "https://Example.com/spec#intro",
                    "https://github.com/rust-lang/rust",
                    "https://en.wikipedia.org/wiki/Rust_(programming_language)"
                ])
            ),
            (
                v(&[]),
                v(&[
                    "https://www.rust-lang.org/learn",
                    "https://crates.io/crates/serde"
                ])
            ),
            (v(&["summary.md"]), v(&[])),
            (v(&["report.pdf"]), v(&["https://docs.example.org/report"])),
            (v(&["chart.png"]), v(&[])),
        ],
        "{events:#?}"
    );
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e["conversation_id"], json!(conv));
        assert_eq!(e["conv"], json!(conv));
        let run = if i < 4 { &run1 } else { &run2 };
        assert_eq!(e["run"], json!(run), "{e}");
    }
    // Entries that did not happen again since are exactly what GET shows.
    let get_files = all["media_and_files"].as_array().unwrap();
    let get_links = all["links"].as_array().unwrap();
    for name in [
        "photo.jpg",
        "spec.pdf",
        "notes.txt",
        "report.pdf",
        "chart.png",
    ] {
        let live_entry = events
            .iter()
            .flat_map(|e| e["added_media_and_files"].as_array().unwrap())
            .find(|f| f["name"] == name)
            .unwrap();
        assert_eq!(
            Some(live_entry),
            get_files.iter().find(|f| f["name"] == name)
        );
    }
    for url in [
        "https://crates.io/crates/serde",
        "https://docs.example.org/report",
        "https://Example.com/spec#intro",
    ] {
        let live_entry = events
            .iter()
            .flat_map(|e| e["added_links"].as_array().unwrap())
            .find(|l| l["url"] == url)
            .unwrap();
        assert_eq!(Some(live_entry), get_links.iter().find(|l| l["url"] == url));
    }
    // A file written again keeps its id.
    let first_summary = &events[2]["added_media_and_files"][0];
    assert_eq!(first_summary["id"], by_name(&all, "summary.md")["id"]);
    assert_eq!(first_summary["run_id"], json!(run1));

    // The trace stays valid with the project file.change events.
    let trace =
        std::fs::read_to_string(s.root.join("sessions").join(&conv).join("trace.jsonl")).unwrap();
    assert!(
        validate_trace_replay(&trace).is_empty(),
        "{:?}",
        validate_trace_replay(&trace)
    );
    let changes: Vec<Value> = trace
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "file.change" && e["root"] == "project")
        .collect();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(changes.iter().all(|e| e["path"] == "out/summary.md"));

    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_and_deleted_conversations_are_not_found() {
    let s = setup().await;
    let sock = s.socket.clone();
    let (sock2, conv) = (sock.clone(), "conv_ZZZZZZZZZZ");
    let (status, v) = blocking(move || assets(&sock2, conv, "")).await;
    assert_eq!(status, 404, "{v}");
    assert!(v["error"].is_string(), "{v}");
    let (sock2, conv) = (sock.clone(), "../etc");
    let (status, _) = blocking(move || assets(&sock2, conv, "")).await;
    assert_eq!(status, 404);

    let c = Client::new(&sock);
    // These turns work in the configured project folder (the mock MCP server writes there),
    // attached on purpose; new conversations otherwise get a folder of their own (#104).
    let project = s.project.display().to_string();
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let messages = blocking(move || {
        c.request("GET", &format!("/v1/conversations/{conv2}/messages"), None)
            .unwrap()
    })
    .await;
    assert_eq!(messages.0, 200);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    blocking(move || {
        c.call("DELETE", &format!("/v1/conversations/{conv2}"), None)
            .unwrap()
    })
    .await;
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (status, v) = blocking(move || assets(&sock2, &conv2, "")).await;
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let messages = blocking(move || {
        c.request("GET", &format!("/v1/conversations/{conv2}/messages"), None)
            .unwrap()
    })
    .await;
    assert_eq!((status, messages.0), (404, 404), "{v}");
    assert_eq!(v["error"], messages.1["error"]);

    s.stop().await;
}

fn no_real_exeat() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("EXEAT_SOCKET").is_none() {
            let sock = std::env::temp_dir().join(format!(
                "planloop-tests-no-exeat-{}.sock",
                std::process::id()
            ));
            std::env::set_var("EXEAT_SOCKET", sock);
        }
    });
}
