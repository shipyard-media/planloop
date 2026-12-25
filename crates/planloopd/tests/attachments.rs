//! Photos and files sent with a message: upload, the copy in the project folder, image input
//! for a model that takes pictures and a note for one that doesn't, the history the apps
//! read back, and the bytes they download.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::stream;
use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

const JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1, 2, 3,
];

#[derive(Clone, Default)]
struct Mock {
    requests: Arc<Mutex<Vec<Value>>>,
    refuse_images: Arc<Mutex<bool>>,
    /// Answers to give next, as deltas, before the usual one.
    script: Arc<Mutex<VecDeque<Vec<Value>>>>,
    /// When set, the model first asks to send this file from the project folder.
    send_file: Arc<Mutex<Option<String>>>,
}

async fn completions(State(st): State<Mock>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap();
    st.requests.lock().unwrap().push(v.clone());
    let has_image = v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["content"].is_array());
    if has_image && *st.refuse_images.lock().unwrap() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"message": "this model does not support image input"}})),
        )
            .into_response();
    }
    if let Some(deltas) = st.script.lock().unwrap().pop_front() {
        let chunks: Vec<Result<Bytes, Infallible>> = deltas
            .into_iter()
            .map(|d| json!({"choices": [{"index": 0, "delta": d}]}))
            .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
            .chain([Ok(Bytes::from("data: [DONE]\n\n"))])
            .collect();
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap();
    }
    let answered = v["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
    if let (Some(path), false) = (st.send_file.lock().unwrap().clone(), answered) {
        let args = json!({"path": path, "caption": "Here is the page."}).to_string();
        let chunks: Vec<Result<Bytes, Infallible>> = [
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":"user__send_file","arguments":""}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]
        .into_iter()
        .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
        .chain([Ok(Bytes::from("data: [DONE]\n\n"))])
        .collect();
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap();
    }
    let chunk =
        |s: &str| json!({"choices":[{"index":0,"delta":{"content":s},"finish_reason":null}]});
    let mut chunks: Vec<Result<Bytes, Infallible>> = [
        chunk("A cat."),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]
    .into_iter()
    .map(|c| Ok(Bytes::from(format!("data: {c}\n\n"))))
    .collect();
    chunks.push(Ok(Bytes::from("data: [DONE]\n\n")));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    project: PathBuf,
    mock: Mock,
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
    let mock = Mock::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://127.0.0.1:{port}/v1");
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "schema: 1\nmodels:\n  default: local/text\n  aliases:\n    local/text: {{ base_url: \"{base}\", model: \"mock-coder\" }}\n    local/eyes: {{ base_url: \"{base}\", model: \"llava:7b\" }}\nexeat:\n  projects: [\"{}\"]\nconversations:\n  auto_title: false\n",
            project.display()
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
        mock,
        socket,
        stop: tx,
        handle,
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// A raw request with a byte body; returns (status, head, body).
fn raw(
    socket: &Path,
    method: &str,
    path: &str,
    ctype: &str,
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: planloop\r\nConnection: close\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    let _ = s.write_all(body);
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head, out[split + 4..].to_vec())
}

fn upload(socket: &Path, conv: &str, name: &str, ctype: &str, body: &[u8]) -> (u16, Value) {
    let (status, _, body) = raw(
        socket,
        "POST",
        &format!("/v1/conversations/{conv}/attachments?name={name}"),
        ctype,
        body,
    );
    (status, serde_json::from_slice(&body).unwrap())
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

fn last_user(req: &Value) -> Value {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_photo_and_a_file_travel_to_the_model_the_project_and_back() {
    let s = setup().await;
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    let conv = blocking(move || c.create_conversation().unwrap()).await;

    // Health says so, so the apps can show the attach button.
    let c = Client::new(&sock);
    let health = blocking(move || c.call("GET", "/v1/health", None).unwrap()).await;
    assert!(health["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("attachments")));

    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (photo, notes, key) = blocking(move || {
        (
            upload(&sock2, &conv2, "IMG%201.jpg", "image/jpeg", JPEG),
            upload(
                &sock2,
                &conv2,
                "notes.txt",
                "text/plain; charset=utf-8",
                b"Buy milk\n",
            ),
            upload(&sock2, &conv2, "id_rsa", "application/octet-stream", b"x"),
        )
    })
    .await;
    assert_eq!(photo.0, 201, "{photo:?}");
    assert_eq!(photo.1["name"], "IMG 1.jpg");
    assert_eq!(photo.1["kind"], "image");
    assert_eq!(photo.1["type"], "image/jpeg");
    assert_eq!(notes.1["kind"], "file");
    assert_eq!(notes.1["type"], "text/plain");
    assert_eq!((key.0, key.1["code"].clone()), (415, json!("secret_file")));

    let ids = json!([photo.1["id"], notes.1["id"]]);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run = blocking(move || {
        send(
            &c,
            &conv2,
            json!({"content": "What is this?", "alias": "local/eyes", "attachments": ids}),
        )
    })
    .await;
    assert_eq!(run["state"], "success", "{run}");

    // The model that takes pictures got the photo as image input, and the text of the note.
    let req = s.mock.requests.lock().unwrap().last().unwrap().clone();
    let user = last_user(&req);
    let parts = user["content"].as_array().expect("parts");
    // Its label, the photo, then the words: what comes first stays the same in later requests.
    let label = parts[0]["text"].as_str().unwrap();
    assert!(label.contains("IMG 1.jpg"), "{label}");
    let text = parts[2]["text"].as_str().unwrap();
    assert!(text.contains("What is this?"), "{text}");
    assert!(text.contains("- IMG 1.jpg (picture, 14 bytes), saved in the project folder as .kip/uploads/IMG 1.jpg"), "{text}");
    assert!(
        text.contains("The text of notes.txt:\n```\nBuy milk\n"),
        "{text}"
    );
    assert!(!req.to_string().contains("planloop_images"));
    assert!(parts[1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/jpeg;base64,/9j/"));

    // Copies in the conversation's own folder, kept out of git (#104), and none in the shared
    // project folder another conversation would see.
    let own = s.root.join("workspaces").join(&conv);
    assert_eq!(
        std::fs::read(own.join(".kip/uploads/IMG 1.jpg")).unwrap(),
        JPEG
    );
    assert_eq!(
        std::fs::read_to_string(own.join(".kip/uploads/notes.txt")).unwrap(),
        "Buy milk\n"
    );
    assert!(own.join(".kip/.gitignore").exists());
    assert!(!s.project.join(".kip").exists());

    // The history the apps read back names the attachments; the bytes download as sent.
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let hist = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{conv2}/messages"), None)
            .unwrap()
    })
    .await;
    let mine = &hist["messages"][0];
    assert_eq!(mine["content"], "What is this?");
    assert_eq!(mine["attachments"][0]["name"], "IMG 1.jpg");
    assert_eq!(mine["attachments"][0]["path"], ".kip/uploads/IMG 1.jpg");
    let (sock2, conv2, id) = (
        sock.clone(),
        conv.clone(),
        photo.1["id"].as_str().unwrap().to_string(),
    );
    let (status, head, bytes) = blocking(move || {
        raw(
            &sock2,
            "GET",
            &format!("/v1/conversations/{conv2}/attachments/{id}"),
            "text/plain",
            b"",
        )
    })
    .await;
    assert_eq!(status, 200);
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: image/jpeg"),
        "{head}"
    );
    assert_eq!(bytes, JPEG);

    // A photo alone, to a model that can't see: the model is told so, in words it can pass on.
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let second =
        blocking(move || upload(&sock2, &conv2, "", "image/png", b"\x89PNG\r\n\x1a\n0000")).await;
    assert_eq!(second.1["name"], "Photo.png");
    let ids = json!([second.1["id"]]);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run = blocking(move || send(&c, &conv2, json!({"content": "", "attachments": ids}))).await;
    assert_eq!(run["state"], "success", "{run}");
    let req = s.mock.requests.lock().unwrap().last().unwrap().clone();
    assert!(req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["content"].is_string()));
    let text = last_user(&req)["content"].as_str().unwrap().to_string();
    assert!(text.ends_with("[The person attached:\n- Photo.png (picture, 12 bytes), saved in the project folder as .kip/uploads/Photo.png]\n\n[You can't see pictures with the model in use, so Photo.png wasn't shown to you. If the person asks about it, say plainly that you can't see pictures right now. You can still work with the file itself.]"), "{text}");
    assert!(text.contains("can't see pictures"), "{text}");

    // Sent once only.
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let again = blocking(move || {
        c.request(
            "POST",
            &format!("/v1/conversations/{conv2}/messages"),
            Some(&json!({"content": "x", "attachments": [second.1["id"]]})),
        )
        .unwrap()
    })
    .await;
    assert_eq!(again.0, 409);

    // The conversation's title comes from what was typed, and the step from what was sent.
    let trace =
        std::fs::read_to_string(s.root.join("sessions").join(&conv).join("trace.jsonl")).unwrap();
    assert!(
        validate_trace_replay(&trace).is_empty(),
        "{:?}",
        validate_trace_replay(&trace)
    );

    let _ = s.stop.send(());
    tokio::time::timeout(Duration::from_secs(10), s.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_that_refuses_pictures_gets_the_message_again_without_them() {
    let s = setup().await;
    *s.mock.refuse_images.lock().unwrap() = true;
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let photo = blocking(move || upload(&sock2, &conv2, "a.jpg", "image/jpeg", JPEG)).await;
    let ids = json!([photo.1["id"]]);
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run = blocking(move || {
        send(
            &c,
            &conv2,
            json!({"content": "Look", "alias": "local/eyes", "attachments": ids}),
        )
    })
    .await;
    assert_eq!(run["state"], "success", "{run}");
    let reqs = s.mock.requests.lock().unwrap().clone();
    // The first try, its retry without stream_options, then the one without the picture.
    assert_eq!(reqs.len(), 3);
    assert!(last_user(&reqs[0])["content"].is_array());
    assert!(last_user(&reqs[2])["content"]
        .as_str()
        .unwrap()
        .contains("can't see pictures"));
    let _ = s.stop.send(());
    tokio::time::timeout(Duration::from_secs(10), s.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The whole life of a receipt photo: seen, noted, gone, and opened again (planloop#180).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_photo_leaves_a_note_and_can_be_opened_again() {
    let s = setup().await;
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let photo = blocking(move || upload(&sock2, &conv2, "Photo.jpg", "image/jpeg", JPEG)).await;
    let id = photo.1["id"].as_str().unwrap().to_string();
    let code = id[id.len() - 6..].to_ascii_lowercase();
    // The note comes cut in pieces, as streams do.
    s.mock.script.lock().unwrap().push_back(vec![
        json!({"content": "It's a receipt from a café.\n\n<pho"}),
        json!({"content": format!("to_note id=\"{code}\">Receipt: 2 coffees, ")}),
        json!({"content": "total $9.40.</photo"}),
        json!({"content": "_note>"}),
    ]);
    let say = |body: Value| {
        let (c, conv2) = (Client::new(&sock), conv.clone());
        async move {
            let run = blocking(move || send(&c, &conv2, body)).await;
            assert_eq!(run["state"], "success", "{run}");
        }
    };
    let eyes =
        |t: String, ids: Value| json!({"content": t, "alias": "local/eyes", "attachments": ids});
    say(eyes("What is this?".into(), json!([id]))).await;
    for n in 1..=4 {
        say(eyes(format!("question {n}"), json!([]))).await;
    }
    let reqs = s.mock.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 5, "no call of its own for the note");
    let images = |r: &Value| r.to_string().matches("data:image/jpeg").count();
    assert_eq!(
        reqs.iter().map(images).collect::<Vec<_>>(),
        [1, 1, 1, 1, 0],
        "it stays for a few messages, then leaves"
    );
    assert!(reqs[0].to_string().contains("photo_note"), "asked once");
    assert!(!reqs[1].to_string().contains("photo_note"));
    let first = &reqs[4]["messages"][1];
    let text = first["content"].as_str().unwrap();
    assert!(
        text.contains(&format!(
            "[Photo {code} (Photo.jpg) isn't in view here. Your own note on it: Receipt: 2 coffees, total $9.40."
        )),
        "{text}"
    );
    assert!(text.contains("photos__open"), "{text}");

    // Up to the newest message, a request starts with the one before it, so a provider finds
    // what it stored. The tools are the same too.
    for w in reqs[1..4].windows(2) {
        let (a, b) = (&w[0]["messages"], &w[1]["messages"]);
        let same = a.as_array().unwrap().len() - 1;
        assert_eq!(a.as_array().unwrap()[..same], b.as_array().unwrap()[..same]);
        assert_eq!(w[0]["tools"], w[1]["tools"]);
    }
    assert!(!reqs[4].to_string().contains("planloop_request"));

    // A question about a detail: the model opens the photo, and gets it after the result.
    let args = json!({"photo": code}).to_string();
    s.mock.script.lock().unwrap().push_back(vec![json!({"tool_calls": [
        {"index": 0, "id": "c1", "type": "function", "function": {"name": "photos__open", "arguments": args}},
    ]})]);
    say(eyes("What did one coffee cost?".into(), json!([]))).await;
    let last = s.mock.requests.lock().unwrap().last().unwrap().clone();
    let msgs = last["messages"].as_array().unwrap();
    let n = msgs.len();
    assert_eq!(msgs[n - 2]["role"], "tool");
    assert_eq!(
        msgs[n - 2]["content"],
        format!("Photo {code} (Photo.jpg) follows.")
    );
    assert!(msgs[n - 1]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/jpeg;base64,"));
    assert!(!last.to_string().contains("planloop_opened"));

    // Nobody sees the note: not in the history, and not in what streamed.
    let trace =
        std::fs::read_to_string(s.root.join("sessions").join(&conv).join("trace.jsonl")).unwrap();
    assert!(!trace.contains("photo_note") && !trace.contains("9.40"));
    assert!(trace.contains("It's a receipt from a café.\""), "{trace}");
    assert!(validate_trace_replay(&trace).is_empty());

    let _ = s.stop.send(());
    tokio::time::timeout(Duration::from_secs(10), s.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_are_limited() {
    let s = setup().await;
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    let conv = blocking(move || c.create_conversation().unwrap()).await;
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let (empty, unknown) = blocking(move || {
        (
            upload(&sock2, &conv2, "a.txt", "text/plain", b""),
            upload(
                &sock2,
                "conv_01NOSUCHCONVERSATION",
                "a.txt",
                "text/plain",
                b"x",
            ),
        )
    })
    .await;
    assert_eq!((empty.0, empty.1["code"].clone()), (400, json!("empty")));
    assert_eq!(unknown.0, 404);
    // Over the body limit: refused before it is kept.
    let (sock2, conv2) = (sock.clone(), conv.clone());
    let big = blocking(move || {
        let body = vec![b'a'; planloopd::attachments::BODY_LIMIT + 1];
        raw(
            &sock2,
            "POST",
            &format!("/v1/conversations/{conv2}/attachments?name=big.txt"),
            "text/plain",
            &body,
        )
        .0
    })
    .await;
    assert_eq!(big, 413);
    assert!(
        !s.root
            .join("sessions")
            .join(&conv)
            .join("attachments")
            .exists()
            || std::fs::read_dir(s.root.join("sessions").join(&conv).join("attachments"))
                .unwrap()
                .count()
                == 0
    );
    let _ = s.stop.send(());
    tokio::time::timeout(Duration::from_secs(10), s.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_sends_a_screenshot_back_and_it_stays_in_the_history() {
    let s = setup().await;
    std::fs::create_dir_all(s.project.join(".kip/screenshots")).unwrap();
    std::fs::write(
        s.project.join(".kip/screenshots/page.png"),
        b"\x89PNG\r\n\x1a\n0000",
    )
    .unwrap();
    *s.mock.send_file.lock().unwrap() = Some("/work/.kip/screenshots/page.png".into());
    let sock = s.socket.clone();
    let c = Client::new(&sock);
    // The screenshot is in the configured project: the conversation works there.
    let project = s.project.display().to_string();
    let conv = blocking(move || c.create_conversation_in(Some(&project)).unwrap()).await;
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let run = blocking(move || send(&c, &conv2, json!({"content": "Show me the page"}))).await;
    assert_eq!(run["state"], "success", "{run}");

    // The model was offered the tool, and told the file went.
    let reqs = s.mock.requests.lock().unwrap().clone();
    assert!(reqs[0]["tools"].to_string().contains("user__send_file"));
    let last = reqs.last().unwrap();
    let result = last["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .starts_with("Sent page.png"),
        "{result}"
    );

    // The history the apps read back has the agent's picture, and its bytes download.
    let (c, conv2) = (Client::new(&sock), conv.clone());
    let hist = blocking(move || {
        c.call("GET", &format!("/v1/conversations/{conv2}/messages"), None)
            .unwrap()
    })
    .await;
    let sent = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant" && m.get("attachments").is_some())
        .unwrap_or_else(|| panic!("{hist}"))
        .clone();
    assert_eq!(sent["content"], "Here is the page.");
    let a = &sent["attachments"][0];
    assert_eq!(
        (a["name"].clone(), a["kind"].clone()),
        (json!("page.png"), json!("image"))
    );
    let (sock2, conv2, id) = (
        sock.clone(),
        conv.clone(),
        a["id"].as_str().unwrap().to_string(),
    );
    let (status, _, bytes) = blocking(move || {
        raw(
            &sock2,
            "GET",
            &format!("/v1/conversations/{conv2}/attachments/{id}"),
            "text/plain",
            b"",
        )
    })
    .await;
    assert_eq!((status, bytes), (200, b"\x89PNG\r\n\x1a\n0000".to_vec()));

    let trace =
        std::fs::read_to_string(s.root.join("sessions").join(&conv).join("trace.jsonl")).unwrap();
    assert!(
        validate_trace_replay(&trace).is_empty(),
        "{:?}",
        validate_trace_replay(&trace)
    );
    let _ = s.stop.send(());
    tokio::time::timeout(Duration::from_secs(10), s.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Never the real exeat on this computer: unless a test has already pointed `EXEAT_SOCKET` at
/// its own mock, it points at a socket that doesn't exist, so no test here can reach a running
/// exeat daemon (and hand it a test key) through `~/.exeat/exeat.sock`.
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
