//! HTTP/1.1 + JSON + SSE on the 0600 Unix socket. Conventions follow exeat's API:
//! JSON bodies, `{"error":"..."}` on any non-2xx, SSE events as one JSON object per `data:` line.
//! The same routes can also be served on a network address for the native apps, behind each
//! paired device's token (`remote`, `devices`; off unless `PLANLOOP_LISTEN` is set).

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::{json, Value};
use tokio::net::UnixListener;

use crate::devices::Devices;
use tokio::sync::broadcast::error::RecvError;

/// Runs `f` with the umask set to `mask`, then restores the previous umask.
///
/// umask is process-wide, so a plain change would also affect files that other threads create
/// meanwhile (the daemon runs `serve` on a tokio runtime, and tests run several in one process).
/// On Linux the calling thread first gets its own fs context with `unshare(CLONE_FS)`, which
/// makes the umask change local to this thread. Threads it spawns later inherit that context,
/// so the umask is restored before returning. If `unshare` fails, `f` runs under the current
/// umask and the caller's chmod still sets the mode.
#[cfg(target_os = "linux")]
fn with_umask<T>(mask: libc::mode_t, f: impl FnOnce() -> T) -> T {
    // SAFETY: unshare(CLONE_FS) needs no privileges and only gives this thread a private copy
    // of the fs context (umask, cwd, root).
    if unsafe { libc::unshare(libc::CLONE_FS) } != 0 {
        return f();
    }
    // SAFETY: umask only changes this thread's file-creation mask after the unshare above.
    let old = unsafe { libc::umask(mask) };
    let out = f();
    // SAFETY: as above.
    unsafe {
        libc::umask(old);
    }
    out
}

/// Binds `sock` so it is 0600 from the start. On Linux: under umask 0177, thread-local (above).
#[cfg(target_os = "linux")]
fn bind_0600(sock: &std::path::Path) -> std::io::Result<UnixListener> {
    with_umask(0o177, || UnixListener::bind(sock))
}

/// Binds `sock` so it is never reachable by other users. Elsewhere (macOS) umask is process-wide,
/// and changing it would race files other threads create, so: bind inside a fresh 0700
/// directory next to `sock`, chmod 0600, then rename the socket into place.
#[cfg(not(target_os = "linux"))]
fn bind_0600(sock: &std::path::Path) -> std::io::Result<UnixListener> {
    bind_via_private_dir(sock)
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn bind_via_private_dir(sock: &std::path::Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::DirBuilderExt;
    let parent = sock.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = parent.unwrap_or(std::path::Path::new("."));
    remove_leftover_bind_dirs(parent);
    // The temporary socket is "<parent>/.bXXXX/s": ".bXXXX/s" is 8 bytes, so the temporary
    // path is len(parent) + 9 bytes (or 9 bytes for a bare file name). serve() only checked
    // the socket path against the 104-byte sun_path limit, so a short socket file name in a
    // long directory can leave the temporary path too long. There is no fallback that binds
    // outside the private 0700 directory; fail with a clear error instead.
    let id = ulid::Ulid::new().to_string();
    let dir = parent.join(format!(".b{}", &id[id.len() - 4..]));
    let tmp = dir.join("s");
    if tmp.as_os_str().len() >= 104 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "temporary bind path {} is too long for a Unix socket ({} bytes, limit 103); use a shorter socket directory or a socket file name of at least 8 bytes, e.g. PLANLOOP_SOCKET=<shorter dir>/planloop.sock",
                tmp.display(),
                tmp.as_os_str().len()
            ),
        ));
    }
    // create (not create_all) fails if the directory exists, so this process owns it.
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let mut bound_tmp = false;
    let result = (|| {
        let listener = UnixListener::bind(&tmp)?;
        bound_tmp = true;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        // hard_link fails with AlreadyExists if the socket path exists, so a socket another
        // daemon created meanwhile is never replaced (rename would replace it).
        std::fs::hard_link(&tmp, sock)?;
        Ok(listener)
    })();
    // Only remove what this call created: the temporary socket if our bind made it, and our
    // own directory if it is empty.
    if bound_tmp {
        let _ = std::fs::remove_file(&tmp);
    }
    let _ = std::fs::remove_dir(&dir);
    result
}

/// Crockford base32, uppercase, as ULID strings use it.
fn is_crockford_upper(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&c))
}

/// Removes bind directories left by a crash between bind and cleanup: ".b" plus exactly 4
/// uppercase Crockford base32 characters (or 8, from 0.1.0 builds). Only a directory whose
/// "s" is a socket that refuses connections is removed; a missing "s" may be a bind that has
/// created its directory but not yet bound, so it is kept. Anything that disappears while
/// another daemon cleans up at the same time (ENOENT) is ignored.
fn remove_leftover_bind_dirs(parent: &std::path::Path) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(".b")) else {
            continue;
        };
        if !((rest.len() == 4 || rest.len() == 8) && is_crockford_upper(rest)) {
            continue;
        }
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let tmp = dir.join("s");
        match std::fs::symlink_metadata(&tmp) {
            Ok(m) if m.file_type().is_socket() => {}
            _ => continue,
        }
        match std::os::unix::net::UnixStream::connect(&tmp) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
            _ => continue,
        }
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let _ = std::fs::remove_dir(&dir);
    }
}

use crate::engine::{ApiError, Engine};
use crate::paths::Paths;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut body = json!({"error": self.1});
        if self.0 == 409 && self.1 == crate::engine::CLIENT_MESSAGE_ID_CONFLICT_MSG {
            body["code"] = json!("client_message_id_conflict");
        }
        (code, Json(body)).into_response()
    }
}

type Api = Result<(StatusCode, Json<Value>), ApiError>;

fn ok(v: Value) -> Api {
    Ok((StatusCode::OK, Json(v)))
}

fn parse_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| ApiError(400, format!("invalid JSON body: {e}")))?;
    if !v.is_object() {
        return Err(ApiError(400, "JSON body must be an object".into()));
    }
    Ok(v)
}

fn query(raw: Option<String>) -> HashMap<String, String> {
    raw.unwrap_or_default()
        .split('&')
        .filter_map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

async fn health(State(e): State<Arc<Engine>>) -> Api {
    ok(e.health())
}

struct ParsedMessageInput<'a> {
    content: &'a str,
    alias: Option<&'a str>,
    toolsets: Option<Vec<String>>,
    attachments: Vec<String>,
    voice: crate::voice::Voice,
    time_zone: Option<&'a str>,
    workflow: Option<&'a str>,
    client_message_id: Option<&'a str>,
    mode: Option<&'a str>,
}

fn parse_message_input<'a>(v: &'a Value) -> Result<ParsedMessageInput<'a>, ApiError> {
    let content = v["content"]
        .as_str()
        .ok_or_else(|| ApiError(400, "`content` (string) is required".into()))?;
    let alias = match &v["alias"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`alias` must be a string".into())),
    };
    let toolsets = match &v["toolsets"] {
        Value::Null => None,
        Value::Array(a) => Some(
            a.iter()
                .map(|x| x.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| ApiError(400, "`toolsets` must be an array of strings".into()))?,
        ),
        _ => {
            return Err(ApiError(
                400,
                "`toolsets` must be an array of strings".into(),
            ))
        }
    };
    let attachments = match &v["attachments"] {
        Value::Null => Vec::new(),
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| ApiError(400, "`attachments` must be an array of ids".into()))?,
        _ => {
            return Err(ApiError(
                400,
                "`attachments` must be an array of ids".into(),
            ))
        }
    };
    let client = match &v["client"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`client` must be a string".into())),
    };
    let voice = crate::voice::Voice::from_client(client);
    let time_zone = match &v["time_zone"] {
        Value::Null => None,
        Value::String(tz) => Some(tz.as_str()),
        _ => return Err(ApiError(400, "`time_zone` must be a string".into())),
    };
    let workflow = match &v["workflow"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => {
            return Err(ApiError(
                400,
                "`workflow` must be a string (\"auto\", \"code\", or \"chat\")".into(),
            ))
        }
    };
    let client_message_id = match &v["client_message_id"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`client_message_id` must be a string".into())),
    };
    let mode = match &v["mode"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => {
            return Err(ApiError(
                400,
                "`mode` must be a string (\"auto\", \"steer\", \"interrupt\", or \"queue\")".into(),
            ))
        }
    };
    Ok(ParsedMessageInput {
        content,
        alias,
        toolsets,
        attachments,
        voice,
        time_zone,
        workflow,
        client_message_id,
        mode,
    })
}

/// `{"project"?: "/abs"}`: a configured project folder to work in. Without it the
/// conversation gets an empty folder of its own (`conversations.workspace`).
fn project_field(v: &Value) -> Result<Option<&str>, ApiError> {
    match &v["project"] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.as_str())),
        _ => Err(ApiError(
            400,
            "`project` must be an absolute folder path or null".into(),
        )),
    }
}

async fn create_conversation(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let title = match &v["title"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`title` must be a string or null".into())),
    };
    let alias = match &v["alias"] {
        Value::Null => match &v["model"] {
            Value::Null => None,
            Value::String(s) => Some(s.as_str()),
            _ => return Err(ApiError(400, "`model` must be a string or null".into())),
        },
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`alias` must be a string or null".into())),
    };
    let msg = match &v["message"] {
        Value::Null => None,
        Value::Object(_) => Some(parse_message_input(&v["message"])?),
        _ => return Err(ApiError(400, "`message` must be an object".into())),
    };
    // Uploads belong to an existing conversation, so a conversation that does not exist yet
    // cannot carry any: upload them after creating it, then send.
    if msg.as_ref().is_some_and(|m| !m.attachments.is_empty()) {
        return Err(ApiError(
            400,
            "`message.attachments` is not supported on `POST /v1/conversations`: attachments must be uploaded to an existing conversation before sending (create the conversation, upload with `POST /v1/conversations/{id}/attachments`, then send)".into(),
        ));
    }
    let project = project_field(&v)?;
    let created = e.create_conversation_with(title, alias, project)?;
    let conv_id = created["id"].as_str().unwrap_or_default().to_string();
    let Some(m) = msg else {
        return Ok((StatusCode::CREATED, Json(created)));
    };
    if let Some(tz) = m.time_zone {
        e.note_time_zone(&conv_id, tz);
    }
    let receipt = match e
        .post_message_with_options(
            &conv_id,
            m.content,
            m.alias.or(alias),
            m.toolsets,
            m.attachments,
            m.voice,
            m.workflow,
            m.client_message_id,
            m.mode,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            let _ = e.delete_conversation_sync_cleanup(&conv_id);
            return Err(err);
        }
    };
    let mut out = created;
    if out.get("alias").is_none() {
        if let Some(a) = receipt["alias"].as_str() {
            out["alias"] = json!(a);
        }
    }
    out["run"] = receipt["run"].clone();
    out["disposition"] = receipt["disposition"].clone();
    out["receipt"] = receipt;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn set_conversation_workspace(
    State(e): State<Arc<Engine>>,
    Path(conv): Path<String>,
    body: Bytes,
) -> Api {
    let v = parse_body(&body)?;
    let project = project_field(&v)?;
    ok(e.set_conversation_workspace(&conv, project)?)
}

async fn list_conversations(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_conversations()?)
}

async fn rename_conversation(
    State(e): State<Arc<Engine>>,
    Path(conv): Path<String>,
    body: Bytes,
) -> Api {
    let v = parse_body(&body)?;
    let title = match &v["title"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`title` must be a string or null".into())),
    };
    ok(e.rename_conversation(&conv, title)?)
}

async fn delete_conversation(State(e): State<Arc<Engine>>, Path(conv): Path<String>) -> Api {
    ok(e.delete_conversation(&conv).await?)
}

async fn reorder_conversations(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let ids = v["ids"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .map(|x| x.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| ApiError(400, "`ids` (array of conversation ids) is required".into()))?;
    ok(e.reorder_conversations(&ids)?)
}

async fn conversation_messages(State(e): State<Arc<Engine>>, Path(conv): Path<String>) -> Api {
    ok(e.conversation_messages(&conv)?)
}

/// `GET /v1/conversations/{id}/assets?kind=image|pdf|file|link&q=<text>`: the conversation's
/// media, files and links for the inspector (`Engine::conversation_assets`).
async fn conversation_assets(
    State(e): State<Arc<Engine>>,
    Path(conv): Path<String>,
    RawQuery(raw): RawQuery,
) -> Api {
    let q = query(raw);
    let kind = q
        .get("kind")
        .map(|v| percent_decode(v))
        .filter(|v| !v.is_empty());
    let needle = q.get("q").map(|v| percent_decode(v));
    ok(e.conversation_assets(&conv, kind.as_deref(), needle.as_deref())?)
}

/// `PUT /v1/conversations/{id}/ticks`: `{"run": "run_…", "item": 0, "done": true}`.
async fn tick(State(e): State<Arc<Engine>>, Path(conv): Path<String>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    match (v["run"].as_str(), v["item"].as_u64(), v["done"].as_bool()) {
        (Some(run), Some(item), Some(done)) => ok(e.tick(&conv, run, item as usize, done)?),
        _ => Err(ApiError::new(400, "send `run`, `item` and `done`")),
    }
}

/// `PUT /v1/conversations/{id}/seen`: the conversation is on someone's screen.
async fn seen(State(e): State<Arc<Engine>>, Path(conv): Path<String>) -> Api {
    ok(e.seen(&conv)?)
}

/// `GET /v1/made?limit=&before=`: what the agent made, across conversations.
async fn made(State(e): State<Arc<Engine>>, RawQuery(raw): RawQuery) -> Api {
    let q = query(raw);
    let before = q
        .get("before")
        .map(|v| percent_decode(v))
        .filter(|v| !v.is_empty());
    let limit = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(60);
    ok(e.made(before.as_deref(), limit)?)
}

/// `GET` and `PUT /v1/looked`: when the person last looked, for "while you were away".
async fn looked(State(e): State<Arc<Engine>>) -> Api {
    ok(e.looked())
}

async fn look(State(e): State<Arc<Engine>>) -> Api {
    ok(e.look()?)
}

async fn post_message(State(e): State<Arc<Engine>>, Path(conv): Path<String>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let m = parse_message_input(&v)?;
    if let Some(tz) = m.time_zone {
        e.note_time_zone(&conv, tz);
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(
            e.post_message_with_options(
                &conv,
                m.content,
                m.alias,
                m.toolsets,
                m.attachments,
                m.voice,
                m.workflow,
                m.client_message_id,
                m.mode,
            )
            .await?,
        ),
    ))
}

/// `POST /v1/conversations/{id}/attachments?name=<file name>`: the body is the file itself,
/// with its Content-Type. Answers `{id, name, type, size, kind}`; refusals carry a `code`
/// (`too_large`, `secret_file`, `empty`) for the apps to put in their own words.
async fn upload_attachment(
    State(e): State<Arc<Engine>>,
    Path(conv): Path<String>,
    RawQuery(raw): RawQuery,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let name = query(raw)
        .get("name")
        .map(|v| percent_decode(v))
        .unwrap_or_default();
    let given = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let result =
        tokio::task::spawn_blocking(move || e.upload(&conv, &name, given.as_deref(), &body));
    match result.await {
        Ok(Ok(meta)) => (StatusCode::CREATED, Json(meta.public())).into_response(),
        Ok(Err(r)) => (
            StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_REQUEST),
            Json(json!({"error": r.message, "code": r.code})),
        )
            .into_response(),
        Err(_) => ApiError(500, "upload failed".into()).into_response(),
    }
}

async fn get_attachment(
    State(e): State<Arc<Engine>>,
    Path((conv, id)): Path<(String, String)>,
) -> Response {
    match e.attachment(&conv, &id) {
        Ok((meta, bytes)) => (
            [
                (axum::http::header::CONTENT_TYPE, meta.mime.clone()),
                (
                    axum::http::header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable".into(),
                ),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    format!("inline; filename*=UTF-8''{}", percent_encode(&meta.name)),
                ),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            ],
            bytes,
        )
            .into_response(),
        Err(err) => err.into_response(),
    }
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn tools(State(e): State<Arc<Engine>>) -> Api {
    ok(e.tools().await?)
}

async fn coding_agents(State(e): State<Arc<Engine>>) -> Api {
    ok(e.coding_agents().await?)
}

/// Adding, updating and removing agents changes the Mac, so on the network only an admin device
/// gets this far (`remote::require_device`).
async fn add_coding_agent(State(e): State<Arc<Engine>>, body: Bytes) -> Response {
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match e.add_coding_agent(&v).await {
        Ok(v) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(err) => ApiError(err.0, err.1).into_response(),
    }
}

async fn update_coding_agent(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Response {
    match e.update_coding_agent(&id).await {
        Ok(v) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(err) => ApiError(err.0, err.1).into_response(),
    }
}

async fn remove_coding_agent(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.remove_coding_agent(&id).await?)
}

async fn coding_agent_sign_in(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.coding_agent_sign_in(&id).await?)
}

/// Takes a key or token. Only the socket and the Mac's own loopback door serve it; the network
/// listener refuses it before it gets here (`remote::require_device`).
async fn sign_in_coding_agent(
    State(e): State<Arc<Engine>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    drop(body);
    match e.sign_in_coding_agent(&id, &v).await {
        Ok(v) if v["account"].is_object() && v.get("saved").is_none() => {
            (StatusCode::ACCEPTED, Json(v)).into_response()
        }
        Ok(v) => Json(v).into_response(),
        Err(err) => ApiError(err.0, err.1).into_response(),
    }
}

/// `?cancel_only=true` stops a sign-in that is waiting without signing the agent out. Any other
/// `cancel_only` value is refused rather than read as a full sign-out.
fn cancel_only(raw: Option<&str>) -> Result<bool, ApiError> {
    let mut cancel_only = false;
    for pair in raw.unwrap_or("").split('&') {
        if let Some(value) = pair.strip_prefix("cancel_only=") {
            match value {
                "true" | "1" => cancel_only = true,
                "false" | "0" => {}
                _ => return Err(ApiError(400, "`cancel_only` is true or false".into())),
            }
        } else if pair == "cancel_only" {
            return Err(ApiError(400, "`cancel_only` is true or false".into()));
        }
    }
    Ok(cancel_only)
}

async fn sign_out_coding_agent(
    State(e): State<Arc<Engine>>,
    Path((id, method)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Api {
    let cancel_only = cancel_only(raw.as_deref())?;
    ok(e.sign_out_coding_agent(&id, &method, cancel_only).await?)
}

async fn model_keys(State(e): State<Arc<Engine>>) -> Api {
    ok(e.model_keys().await?)
}

/// Takes a model service's key. The socket and the Mac's own door only, like a sign-in.
async fn save_model_key(
    State(e): State<Arc<Engine>>,
    Path(service): Path<String>,
    body: Bytes,
) -> Api {
    let v = parse_body(&body)?;
    drop(body);
    ok(e.save_model_key(&service, &v).await?)
}

async fn remove_model_key(State(e): State<Arc<Engine>>, Path(service): Path<String>) -> Api {
    ok(e.remove_model_key(&service).await?)
}

async fn web_search(State(e): State<Arc<Engine>>) -> Api {
    ok(e.web_search().await?)
}

async fn set_web_search(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    ok(e.set_web_search(&v).await?)
}

async fn access(State(e): State<Arc<Engine>>) -> Api {
    ok(e.access().await?)
}

/// What Kip may reach is chosen on the owner's Mac only: a choice that opens every website
/// shouldn't be a tap away on a phone someone else picks up.
fn mac_owner_only(caller: &CallerExt) -> Result<(), ApiError> {
    if is_owner_mac(caller) {
        return Ok(());
    }
    Err(ApiError(
        403,
        "this is changed with Kip on the Mac that runs it".into(),
    ))
}

async fn set_new_sites(State(e): State<Arc<Engine>>, caller: CallerExt, body: Bytes) -> Api {
    mac_owner_only(&caller)?;
    let v = parse_body(&body)?;
    ok(e.set_new_sites(&v).await?)
}

async fn update_access(State(e): State<Arc<Engine>>, caller: CallerExt) -> Api {
    mac_owner_only(&caller)?;
    ok(e.update_access().await?)
}

/// The sign-in and key routes alone: what the Mac's loopback door serves.
fn sign_in_routes(engine: Arc<Engine>) -> Router {
    Router::new()
        .route(
            "/v1/coding-agents/{id}/sign-in",
            get(coding_agent_sign_in).post(sign_in_coding_agent),
        )
        .route(
            "/v1/coding-agents/{id}/sign-in/{method}",
            axum::routing::delete(sign_out_coding_agent),
        )
        .route("/v1/keys", get(model_keys))
        .route(
            "/v1/keys/{service}",
            put(save_model_key).delete(remove_model_key),
        )
        .with_state(engine)
}

async fn plans(State(e): State<Arc<Engine>>) -> Api {
    ok(e.plans().await?)
}

async fn add_plan_tool(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Response {
    match e.add_plan_tool(&id).await {
        Ok(v) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(err) => ApiError(err.0, err.1).into_response(),
    }
}

async fn do_it_later(State(e): State<Arc<Engine>>, Path(id): Path<String>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    ok(e.do_it_later(&id, &v)?)
}

async fn answer_plan_offer(State(e): State<Arc<Engine>>) -> Api {
    ok(e.answer_plan_offer()?)
}

async fn plan_sign_in(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.plan_sign_in(&id).await?)
}

async fn start_plan_sign_in(
    State(e): State<Arc<Engine>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Api {
    let v = if body.is_empty() {
        json!({})
    } else {
        parse_body(&body)?
    };
    ok(e.start_plan_sign_in(&id, &v).await?)
}

async fn end_plan_sign_in(
    State(e): State<Arc<Engine>>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Api {
    ok(e.end_plan_sign_in(&id, cancel_only(raw.as_deref())?)
        .await?)
}

async fn models(State(e): State<Arc<Engine>>) -> Api {
    ok(e.models().await?)
}

async fn get_coding_workflow(State(e): State<Arc<Engine>>) -> Api {
    ok(e.get_coding_workflow().await?)
}

async fn put_coding_workflow(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    ok(e.put_coding_workflow(&v).await?)
}

/// `{"alias": "…"}` or `{"alias": null}`.
fn alias_body(body: &Bytes) -> Result<Option<String>, ApiError> {
    let v = parse_body(body)?;
    match &v["alias"] {
        Value::Null => Ok(None),
        Value::String(s) if !s.trim().is_empty() => Ok(Some(s.clone())),
        _ => Err(ApiError(
            400,
            "`alias` must be a model alias or null".into(),
        )),
    }
}

async fn set_default_model(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let alias = alias_body(&body)?;
    ok(e.set_default_model(alias.as_deref()).await?)
}

/// `PUT /v1/default-agent` `{"agent": "claude"}` or `{"agent": null}`: any paired device may
/// pick which added coding agent runs by default; adding and signing in stay on the Mac.
async fn set_default_agent(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let agent = match &v["agent"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "agent must be a string or null".into())),
    };
    ok(e.set_default_agent(agent).await?)
}

async fn set_conversation_model(
    State(e): State<Arc<Engine>>,
    Path(conv): Path<String>,
    body: Bytes,
) -> Api {
    let alias = alias_body(&body)?;
    ok(e.set_conversation_model(&conv, alias.as_deref()).await?)
}

/// Change on a settings card: applies what Kip offered in that conversation (kip#99). Any
/// paired device may tap it, as any may change these settings in Settings.
async fn apply_settings_offer(
    State(e): State<Arc<Engine>>,
    Path((conv, tc)): Path<(String, String)>,
) -> Api {
    ok(e.apply_settings_offer(&conv, &tc).await?)
}

/// Not Now on a settings card.
async fn dismiss_settings_offer(
    State(e): State<Arc<Engine>>,
    Path((conv, tc)): Path<(String, String)>,
) -> Api {
    ok(e.dismiss_settings_offer(&conv, &tc).await?)
}

/// Not Now on the card of a model Kip suggested (kip#220).
async fn dismiss_model_offer(
    State(e): State<Arc<Engine>>,
    Path((conv, tc)): Path<(String, String)>,
) -> Api {
    ok(e.dismiss_model_offer(&conv, &tc)?)
}

async fn apple_connections(State(e): State<Arc<Engine>>) -> Api {
    ok(e.apple_connections().await?)
}

/// `{"enabled": true}` or `{"enabled": false}`.
async fn set_apple_connection(
    State(e): State<Arc<Engine>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Api {
    let Some(enabled) = parse_body(&body)?["enabled"].as_bool() else {
        return Err(ApiError(400, "`enabled` must be true or false".into()));
    };
    ok(e.set_apple_connection(&id, enabled).await?)
}

async fn approvals(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_approvals().await)
}

/// Body optional: `{"always": true}` is "Always Allow" for an exeat ask, `{"every": true}` keeps
/// what it installs for every chat.
async fn approve(State(e): State<Arc<Engine>>, Path(id): Path<String>, body: Bytes) -> Api {
    let body = parse_body(&body)?;
    let always = body["always"].as_bool().unwrap_or(false);
    // An iPhone's own proof of what it allowed, for the Mac that runs it (`mac.run`).
    if let Some(proof) = body["proof"].as_str() {
        e.macs.note_proof(&id, proof);
    }
    // "Allow All in This Chat" on the same card.
    if body["chat"].is_object() || body["chat"] == true {
        e.macs.note_chat(&id, &body["chat"]);
    }
    let every = body["every"].as_bool().unwrap_or(false);
    ok(e.decide_approval_as(&id, true, always, every).await?)
}

async fn profile(
    State(e): State<Arc<Engine>>,
    caller: Option<axum::Extension<crate::devices::Caller>>,
) -> Api {
    ok(e.profile(caller.as_deref()).await?)
}

/// Kip on the Mac's latest health report, for every paired device.
async fn doctor(State(e): State<Arc<Engine>>) -> Api {
    ok(e.doctor())
}

/// Kip on the Mac sends its health report (the socket or an admin device only).
async fn set_doctor(
    State(e): State<Arc<Engine>>,
    caller: Option<axum::Extension<crate::devices::Caller>>,
    body: Bytes,
) -> Api {
    ok(e.set_doctor(caller.as_deref(), &parse_body(&body)?)?)
}

/// Another device asks Kip on the Mac to run a fix its report offers them.
async fn request_doctor_fix(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    ok(e.request_doctor_fix(&parse_body(&body)?)?)
}

async fn set_profile(
    State(e): State<Arc<Engine>>,
    caller: Option<axum::Extension<crate::devices::Caller>>,
    body: Bytes,
) -> Api {
    ok(e.set_profile(caller.as_deref(), &parse_body(&body)?)
        .await?)
}

async fn usage(State(e): State<Arc<Engine>>) -> Api {
    ok(e.usage().await?)
}

/// `{"daily_tokens": 2000000}`, or `{"daily_tokens": null}` for the standard limit.
async fn set_usage_limit(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let tokens = match &v["daily_tokens"] {
        Value::Null => None,
        n => Some(n.as_u64().ok_or_else(|| {
            ApiError(
                400,
                "`daily_tokens` must be a whole number of tokens or null".into(),
            )
        })?),
    };
    ok(e.set_usage_limit(tokens).await?)
}

/// `{"usd": 10}` for one request, or `{"usd": null}` for no limit.
async fn set_request_limit(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let usd = match v.get("usd") {
        Some(Value::Null) => None,
        Some(n) if n.is_number() => n.as_f64(),
        _ => return Err(ApiError(400, "`usd` must be a number or null".into())),
    };
    ok(e.set_request_limit(usd).await?)
}

/// `{"tokens": 1000000}`: more for today only.
async fn raise_usage_limit(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let tokens = v["tokens"]
        .as_u64()
        .ok_or_else(|| ApiError(400, "`tokens` must be a whole number".into()))?;
    ok(e.raise_usage_limit(tokens).await?)
}

async fn sites(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_sites().await?)
}

async fn remove_site(State(e): State<Arc<Engine>>, Path(site): Path<String>) -> Api {
    ok(e.remove_site(&site).await?)
}

async fn installs(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_installs().await?)
}

async fn remove_install(State(e): State<Arc<Engine>>, Path(kind): Path<String>) -> Api {
    ok(e.remove_install(&kind).await?)
}

async fn skills(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_skills().await?)
}

/// `PUT /v1/skills/{name}` `{"on": true}`: turns a skill on or off, from the next message on.
async fn set_skill(State(e): State<Arc<Engine>>, Path(name): Path<String>, body: Bytes) -> Api {
    let Some(on) = parse_body(&body)?["on"].as_bool() else {
        return Err(ApiError(400, "`on` must be true or false".into()));
    };
    ok(e.set_skill(&name, on).await?)
}

async fn remove_skill(State(e): State<Arc<Engine>>, Path(name): Path<String>) -> Api {
    ok(e.remove_skill(&name).await?)
}

/// `GET /v1/schedule[?conv=…][&finished=1]`: the reminders and scheduled tasks waiting (and
/// with `finished`, those that went off or were cancelled this week), soonest first.
async fn schedule(State(e): State<Arc<Engine>>, RawQuery(raw): RawQuery) -> Api {
    let q = query(raw);
    let finished = q.get("finished").is_some_and(|v| v == "1" || v == "true");
    let items: Vec<Value> = e
        .schedule
        .list(q.get("conv").map(String::as_str), finished)
        .iter()
        .map(|i| i.view())
        .collect();
    ok(json!({ "items": items }))
}

/// `DELETE /v1/schedule/{id}`: cancels one that is still waiting.
async fn cancel_scheduled(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.cancel_scheduled(&id)?)
}

/// `POST /v1/schedule/{id}/done`: the person is done with a reminder that went off.
async fn check_off_scheduled(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.check_off_scheduled(&id)?)
}

/// `POST /v1/schedule/{id}/later` with `{"minutes": 10}`: it goes off again then.
async fn move_scheduled(State(e): State<Arc<Engine>>, Path(id): Path<String>, body: Bytes) -> Api {
    let minutes = if body.is_empty() {
        10
    } else {
        parse_body(&body)?["minutes"].as_i64().unwrap_or(10)
    };
    ok(e.move_scheduled(&id, minutes)?)
}

async fn deny(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.decide_approval(&id, false).await?)
}

async fn answer(State(e): State<Arc<Engine>>, Path(id): Path<String>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let text = v["text"]
        .as_str()
        .ok_or_else(|| ApiError(400, "`text` (string) is required".into()))?;
    ok(e.answer_question(&id, text).await?)
}

async fn memory_search(State(e): State<Arc<Engine>>, RawQuery(raw): RawQuery) -> Api {
    let q = query(raw)
        .get("q")
        .map(|v| percent_decode(v))
        .unwrap_or_default();
    ok(e.memory_search(&q).await?)
}

/// `+` and `%XX` decoding for query values.
fn percent_decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                Some(x) => {
                    out.push(x);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn run_steps(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.run_steps(&id)?)
}

async fn get_run(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.get_run(&id)?)
}

async fn cancel_run(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.cancel_run(&id)?)
}

/// `GET /v1/events[?conv=…][&run=…]`. Starts with a `: connected` comment so a client knows
/// it is subscribed before it posts a message.
async fn events(
    State(e): State<Arc<Engine>>,
    RawQuery(raw): RawQuery,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let q = query(raw);
    let (conv, run) = (q.get("conv").cloned(), q.get("run").cloned());
    let rx = e.subscribe();
    let stop = e.shutdown.clone();
    let hello = stream::once(async { Ok::<_, Infallible>(Event::default().comment("connected")) });
    let live = stream::unfold((rx, stop), move |(mut rx, stop)| {
        let (conv, run) = (conv.clone(), run.clone());
        async move {
            loop {
                let got = tokio::select! {
                    _ = stop.cancelled() => return None,
                    g = rx.recv() => g,
                };
                match got {
                    Ok(ev) => {
                        if conv.as_ref().is_some_and(|c| *c != ev.conv)
                            || run.as_ref().is_some_and(|r| *r != ev.run)
                        {
                            continue;
                        }
                        let data = serde_json::to_string(&ev.json).unwrap_or_default();
                        return Some((Ok(Event::default().data(data)), (rx, stop)));
                    }
                    Err(RecvError::Lagged(n)) => {
                        let data = json!({"type": "lagged", "missed": n}).to_string();
                        return Some((Ok(Event::default().data(data)), (rx, stop)));
                    }
                    Err(RecvError::Closed) => return None,
                }
            }
        }
    });
    Sse::new(hello.chain(live)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

async fn not_found() -> ApiError {
    ApiError(404, "no such route".into())
}

async fn method_not_allowed() -> ApiError {
    ApiError(405, "method not allowed".into())
}

pub fn router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route(
            "/v1/conversations",
            get(list_conversations).post(create_conversation),
        )
        .route("/v1/conversations/order", put(reorder_conversations))
        .route(
            "/v1/conversations/{id}",
            axum::routing::patch(rename_conversation).delete(delete_conversation),
        )
        .route(
            "/v1/conversations/{id}/messages",
            get(conversation_messages).post(post_message),
        )
        .route("/v1/conversations/{id}/assets", get(conversation_assets))
        .route("/v1/conversations/{id}/ticks", axum::routing::put(tick))
        .route("/v1/conversations/{id}/seen", axum::routing::put(seen))
        .route("/v1/made", get(made))
        .route("/v1/looked", get(looked).put(look))
        .route(
            "/v1/conversations/{id}/attachments",
            post(upload_attachment).layer(axum::extract::DefaultBodyLimit::max(
                crate::attachments::BODY_LIMIT,
            )),
        )
        .route(
            "/v1/conversations/{id}/attachments/{att}",
            get(get_attachment),
        )
        .route(
            "/v1/conversations/{id}/model",
            axum::routing::put(set_conversation_model),
        )
        .route(
            "/v1/conversations/{id}/workspace",
            axum::routing::put(set_conversation_workspace),
        )
        .route(
            "/v1/conversations/{id}/settings-offers/{tc}/apply",
            post(apply_settings_offer),
        )
        .route(
            "/v1/conversations/{id}/settings-offers/{tc}/dismiss",
            post(dismiss_settings_offer),
        )
        .route(
            "/v1/conversations/{id}/model-offers/{tc}/dismiss",
            post(dismiss_model_offer),
        )
        .route("/v1/tools", get(tools))
        .route(
            "/v1/coding-agents",
            get(coding_agents).post(add_coding_agent),
        )
        .route(
            "/v1/coding-agents/{id}",
            axum::routing::delete(remove_coding_agent),
        )
        .route("/v1/coding-agents/{id}/update", post(update_coding_agent))
        .route("/v1/plans", get(plans))
        .route("/v1/plans/offer/dismiss", post(answer_plan_offer))
        .route("/v1/plans/{id}/tool", post(add_plan_tool))
        .route("/v1/plans/{id}/later", post(do_it_later))
        .route(
            "/v1/plans/{id}/sign-in",
            get(plan_sign_in)
                .post(start_plan_sign_in)
                .delete(end_plan_sign_in),
        )
        .route("/v1/models", get(models))
        .route("/v1/models/default", axum::routing::put(set_default_model))
        .route("/v1/web-search", get(web_search).put(set_web_search))
        .route("/v1/access", get(access))
        .route("/v1/access/new-sites", axum::routing::put(set_new_sites))
        .route("/v1/access/update", post(update_access))
        .route(
            "/v1/workflows/coding",
            get(get_coding_workflow).put(put_coding_workflow),
        )
        .route("/v1/default-agent", axum::routing::put(set_default_agent))
        .route("/v1/approvals", get(approvals))
        .route("/v1/approvals/{id}/approve", post(approve))
        .route("/v1/approvals/{id}/deny", post(deny))
        .route("/v1/approvals/{id}/answer", post(answer))
        .route("/v1/profile", get(profile).put(set_profile))
        .route("/v1/doctor", get(doctor).put(set_doctor))
        .route("/v1/doctor/fixes", post(request_doctor_fix))
        .route("/v1/usage", get(usage))
        .route("/v1/usage/limit", put(set_usage_limit))
        .route("/v1/usage/raise", post(raise_usage_limit))
        .route("/v1/usage/request-limit", put(set_request_limit))
        .route("/v1/connections/apple", get(apple_connections))
        .route(
            "/v1/connections/apple/{id}",
            axum::routing::put(set_apple_connection),
        )
        .route("/v1/sites", get(sites))
        .route("/v1/sites/{site}", axum::routing::delete(remove_site))
        .route("/v1/installs", get(installs))
        .route("/v1/installs/{kind}", axum::routing::delete(remove_install))
        .route("/v1/skills", get(skills))
        .route("/v1/skills/{name}", put(set_skill).delete(remove_skill))
        .route("/v1/schedule", get(schedule))
        .route("/v1/schedule/{id}", axum::routing::delete(cancel_scheduled))
        .route("/v1/schedule/{id}/done", post(check_off_scheduled))
        .route("/v1/schedule/{id}/later", post(move_scheduled))
        .route("/v1/memory/search", get(memory_search))
        .route("/v1/runs/{id}", get(get_run))
        .route("/v1/runs/{id}/steps", get(run_steps))
        .route("/v1/runs/{id}/cancel", post(cancel_run))
        .route("/v1/events", get(events))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(engine.clone())
        .merge(sign_in_routes(engine))
}

/// `/v1/connections…`: the GitHub and Google connections exeat keeps on the Mac, passed through
/// to exeat. Google's sign-in finishes on the Mac too: a device hands over the address Google
/// sent it back to, and exeat trades the code with the verifier only it holds.
/// The token never comes through here: a sign-in is a code the person types on GitHub, and the
/// token stays in exeat. Forgetting the sign-in and cloning into a folder on the Mac are for the
/// Mac (the socket or an admin device); status, sign-in, the repository list, a pull request's
/// state and Merge work from any paired device, since Kip offers Merge where the person reads
/// the result.
fn connections_router() -> Router {
    Router::new()
        .route("/v1/connections", get(connections_pass))
        .route(
            "/v1/connections/{*rest}",
            axum::routing::any(connections_pass),
        )
}

/// exeat's connector list with each address cut to its host, the services a person can pick
/// from, and the sign-in page to open when one was just started.
fn connector_list(v: &Value) -> Value {
    let servers: Vec<Value> = v["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let host = s["host"].as_str().map(str::to_string).unwrap_or_else(|| {
                reqwest::Url::parse(s["url"].as_str().unwrap_or(""))
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default()
            });
            json!({
                "name": s["name"],
                "title": s["title"],
                "host": host,
                "has_token": s["has_token"].as_bool().unwrap_or(false),
                "signed_in": s["signed_in"].as_bool().unwrap_or(false),
                "needs_sign_in": s["needs_sign_in"].as_bool().unwrap_or(false),
                "added": s["added"],
            })
        })
        .collect();
    let mut out = json!({ "servers": servers });
    // An exeat from before the list has no services: leaving the key out tells Kip so.
    if let Some(services) = v["services"].as_array() {
        out["services"] = services
            .iter()
            .map(|s| json!({"id": s["id"], "title": s["title"], "about": s["about"], "host": s["host"]}))
            .collect();
    }
    if let Some(page) = v["sign_in"]["auth_url"].as_str() {
        out["sign_in"] = json!({ "auth_url": page });
    }
    out
}

/// Whether a path answers with the connector list, however its slashes are written: the
/// routing and exeat both trim them, so the host-only cut must too.
fn is_connector_list(path: &str) -> bool {
    let path = path.trim_matches('/');
    path == "v1/connections/mcp" || path.starts_with("v1/connections/mcp/")
}

/// The routes exeat serves under `/v1/connections`, and whether only the Mac may call them.
pub(crate) fn connection_route(method: &str, path: &str) -> Option<bool> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let name_ok = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let number_ok =
        |p: &str| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit());
    match (method, parts.as_slice()) {
        ("GET", ["v1", "connections"]) | ("GET", ["v1", "connections", "github"]) => Some(false),
        ("POST" | "DELETE", ["v1", "connections", "github", "sign-in"]) => Some(false),
        ("POST", ["v1", "connections", "github", "repos", "refresh"]) => Some(false),
        ("GET", ["v1", "connections", "github", "pulls", o, r, n])
            if name_ok(o) && name_ok(r) && number_ok(n) =>
        {
            Some(false)
        }
        ("POST", ["v1", "connections", "github", "pulls", o, r, n, "merge"])
            if name_ok(o) && name_ok(r) && number_ok(n) =>
        {
            Some(false)
        }
        ("GET", ["v1", "connections", "google"]) => Some(false),
        ("POST" | "DELETE", ["v1", "connections", "google", "sign-in"]) => Some(false),
        ("POST", ["v1", "connections", "google", "sign-in", "finish"]) => Some(false),
        ("DELETE", ["v1", "connections", "google"]) => Some(true),
        ("DELETE", ["v1", "connections", "github"]) => Some(true),
        ("POST", ["v1", "connections", "github", "clone"]) => Some(true),
        // Remote MCP servers (connectors): any paired device may see the list, sign in to a
        // service on exeat's own list or one the Mac already added, and remove one. The device
        // hands over the address the service sent it back to, and exeat trades the code with
        // the verifier only it holds. Adding one by address goes from the Mac straight to
        // exeat, so a token never passes here.
        ("GET", ["v1", "connections", "mcp"]) => Some(false),
        ("DELETE", ["v1", "connections", "mcp", n]) if name_ok(n) => Some(false),
        ("POST" | "DELETE", ["v1", "connections", "mcp", n, "sign-in"]) if name_ok(n) => {
            Some(false)
        }
        ("POST", ["v1", "connections", "mcp", n, "sign-in", "finish"]) if name_ok(n) => Some(false),
        _ => None,
    }
}

async fn connections_pass(
    method: axum::http::Method,
    uri: axum::http::Uri,
    caller: Option<axum::Extension<crate::devices::Caller>>,
    body: Bytes,
) -> Api {
    let path = uri.path();
    let Some(mac_only) = connection_route(method.as_str(), path) else {
        return Err(ApiError(404, "no such route".into()));
    };
    if mac_only && caller.as_ref().is_some_and(|c| !c.0.admin) {
        return Err(ApiError(
            403,
            "only the Mac that runs the agent can do that".into(),
        ));
    }
    // Connectors are the Mac owner's. exeat refuses a family member's space too; this answer
    // doesn't depend on it.
    if is_connector_list(path) && crate::exeat::person_header().is_some() {
        return Err(ApiError(
            403,
            "only the owner of this Mac can use or change connectors".into(),
        ));
    }
    let v = parse_body(&body)?;
    let c = crate::exeat::Client::from_env()
        .ok_or_else(|| ApiError(503, "cannot find exeat's socket".into()))?;
    let limit = if path.ends_with("/clone") {
        Duration::from_secs(600)
    } else {
        Duration::from_secs(30)
    };
    let send = (method != axum::http::Method::GET).then_some(&v);
    let r = c
        .request_within(method.as_str(), path, send, limit)
        .await
        .map_err(|e| ApiError(503, planloop_contract::redact_secrets(&e)))?;
    let status = StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_GATEWAY);
    if r.ok() && is_connector_list(path) {
        // A connector's address can carry a secret in its path or query: paired devices get
        // its host and nothing more.
        return Ok((status, Json(connector_list(&r.json()))));
    }
    if r.ok() {
        Ok((status, Json(r.json())))
    } else {
        Err(ApiError(
            r.status,
            planloop_contract::redact_secrets(&r.error()),
        ))
    }
}

/// A request from a device of someone else's space goes to that space's planloopd; the
/// owner's, and the routes about people and devices, are answered here.
async fn forward_to_space(
    State(spaces): State<Option<Arc<crate::spaces::Spaces>>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let person = req
        .extensions()
        .get::<crate::devices::Caller>()
        .map(|c| c.person.clone());
    match (person, spaces) {
        (Some(p), Some(spaces))
            if p != crate::people::OWNER && !crate::spaces::stays_here(req.uri().path()) =>
        {
            spaces.forward(&p, req).await
        }
        (Some(p), None) if p != crate::people::OWNER => ApiError(
            503,
            "this Mac can't run a space for anyone else right now".into(),
        )
        .into_response(),
        _ => next.run(req).await,
    }
}

/// What the device routes need: the devices, and how to find the address a pairing link
/// points at.
#[derive(Clone)]
struct DeviceState {
    /// The owner's engine, which knows the keys and models a family member can use.
    engine: Arc<Engine>,
    devices: Arc<Devices>,
    /// The people on this Mac besides the owner, and the planloopd that serves each one's space.
    people: Arc<crate::people::People>,
    spaces: Option<Arc<crate::spaces::Spaces>>,
    reach: Reach,
    /// The Mac's own sign-in door, `http://127.0.0.1:<port>`, once it is listening.
    door: Arc<std::sync::OnceLock<String>>,
}

/// Where a phone reaches the network listener. Worked out for each pairing code, because
/// Tailscale can be turned on, off or set up while planloopd runs.
#[derive(Clone, Debug, Default)]
pub struct Reach {
    /// The bound network listener, if there is one.
    pub addr: Option<SocketAddr>,
    /// `PLANLOOP_PUBLIC_URL`, which wins.
    pub public_url: Option<String>,
    pub tailscale: crate::tailscale::Tailscale,
}

impl Reach {
    /// The address a pairing link points at, or why there's none. Never a loopback address,
    /// which no other device can reach: a listener on loopback is reached through
    /// `tailscale serve`, found with the Tailscale CLI.
    pub async fn url(&self) -> Result<String, crate::tailscale::Problem> {
        use crate::tailscale::Problem;
        if let Some(u) = &self.public_url {
            return Ok(u.clone());
        }
        let addr = self.addr.ok_or(Problem::NoListener)?;
        if addr.ip().is_loopback() {
            self.tailscale.url_for(addr.port()).await
        } else {
            Ok(crate::remote::Remote::base_url(addr))
        }
    }

    /// The listener's port, for messages; 0 with none.
    pub fn port(&self) -> u16 {
        self.addr.map(|a| a.port()).unwrap_or(0)
    }
}

/// `{url, link}` for a pairing code, or `{url: null, link: null, problem: {code, message}}`.
fn pairing_fields(url: Result<String, crate::tailscale::Problem>, port: u16, code: &str) -> Value {
    match url {
        Ok(u) => json!({
            "url": u,
            "link": crate::remote::pair_link(&u, code),
        }),
        Err(p) => json!({
            "url": null,
            "link": null,
            "problem": {"code": p.code(), "message": p.message(port)},
        }),
    }
}

/// `/v1/devices…`: list and remove paired devices and make pairing codes. On the socket for
/// the owner; on the network only for an admin device (`remote::require_device`).
fn device_router(state: DeviceState) -> Router {
    Router::new()
        .route("/v1/devices", get(list_devices))
        .route("/v1/devices/pairing", post(new_pairing_code))
        .route("/v1/devices/pairing/tailscale", post(serve_with_tailscale))
        .route("/v1/devices/this-mac", get(this_mac))
        .route("/v1/devices/{id}", axum::routing::delete(remove_device))
        .route("/v1/me", get(me))
        .route("/v1/people", get(list_people).post(add_person))
        .route(
            "/v1/people/{id}",
            axum::routing::patch(rename_person).delete(remove_person),
        )
        .route("/v1/people/{id}/pairing", post(person_pairing_code))
        .route(
            "/v1/people/{id}/model",
            axum::routing::put(set_person_model),
        )
        .with_state(state)
}

type CallerExt = Option<axum::Extension<crate::devices::Caller>>;

/// The person a request is for: the device's, or the owner's on the socket.
fn person_of(caller: &CallerExt) -> String {
    caller
        .as_ref()
        .map(|c| c.0.person.clone())
        .unwrap_or_else(|| crate::people::OWNER.to_string())
}

/// The owner's Mac: the socket, or an admin device.
fn is_owner_mac(caller: &CallerExt) -> bool {
    caller.as_ref().is_none_or(|c| c.0.admin)
}

/// Who may add and remove people: the owner's Mac, and every device of the person who set Kip
/// up, so they can do it from their phone or their own Mac login when Kip runs in a login of
/// its own.
fn manages_people(caller: &CallerExt) -> bool {
    is_owner_mac(caller) || person_of(caller) == crate::people::OWNER
}

fn owner_only() -> ApiError {
    ApiError(
        403,
        "only the person who set up Kip can change who uses it".into(),
    )
}

fn person_json(p: &crate::people::Person) -> Value {
    json!({"id": p.id, "name": p.name, "created": p.created, "owner": false})
}

/// `GET /v1/me`: whose space this device works in, so an app can show their name and leave
/// out what only the Mac's owner can change.
async fn me(State(s): State<DeviceState>, caller: CallerExt) -> Api {
    let person = person_of(&caller);
    let owner = person == crate::people::OWNER;
    let name = if owner {
        None
    } else {
        s.people.get(&person).map(|p| p.name)
    };
    // Whether Kip can answer this family member at all: until a key is saved, only the person
    // who set Kip up can change that (kip#202).
    let can_chat = if owner {
        Value::Null
    } else {
        json!(s.engine.family_can_chat(&person).await)
    };
    ok(json!({
        "can_chat": can_chat,
        "person": {"id": person, "name": name, "owner": owner},
        "device": caller.as_ref().map(|c| json!({"id": c.0.id, "admin": c.0.admin})),
        "manages_people": manages_people(&caller),
    }))
}

/// `GET /v1/people`: the owner and everyone else with a space here, by name, so sharing can
/// offer them. Never anything of their spaces, but for the model each one's Kip answers with,
/// which only those who manage people see: `model` on each person, and on `new_person` what
/// someone added now would get (`null` alias and `can_chat: false` while no key is saved).
async fn list_people(State(s): State<DeviceState>, caller: CallerExt) -> Api {
    let me = person_of(&caller);
    let mut out = vec![
        json!({"id": crate::people::OWNER, "name": null, "owner": true, "me": me == crate::people::OWNER}),
    ];
    let family = s.people.list().map_err(|e| ApiError(500, e))?;
    let models = if manages_people(&caller) {
        let ids: Vec<&str> = family.iter().map(|p| p.id.as_str()).collect();
        Some(s.engine.family_models(&ids).await)
    } else {
        None
    };
    let devices = s.devices.list().unwrap_or_default();
    for (i, p) in family.iter().enumerate() {
        let mut v = person_json(p);
        v["me"] = json!(p.id == me);
        if let Some((each, _)) = &models {
            v["model"] = each[i].clone();
            // How many devices they use Kip on, so an app sees a new one join.
            v["devices"] = json!(devices.iter().filter(|d| d.person == p.id).count());
        }
        out.push(v);
    }
    let mut body = json!({ "people": out });
    if let Some((_, new_person)) = models {
        body["new_person"] = json!({ "model": new_person });
    }
    ok(body)
}

/// `POST /v1/people` `{"name": "Sam"}`: someone new gets a space, and a pairing code for their
/// first device (Kip in their own Mac login, or their phone). Only the person who set up Kip.
/// `alias` is the model their Kip answers with from the first message: one behind a saved key or
/// a local one, never one from the owner's plan. Without it, Kip picks one (`family_models`).
async fn add_person(State(s): State<DeviceState>, caller: CallerExt, body: Bytes) -> Api {
    if !manages_people(&caller) {
        return Err(owner_only());
    }
    let v = parse_body(&body)?;
    let name = v["name"].as_str().unwrap_or("");
    let model = match v["alias"].as_str() {
        Some(a) => Some((a, s.engine.family_choosable(a).await?)),
        None => None,
    };
    let person = s.people.add(name).map_err(|e| ApiError(400, e))?;
    if let Some((alias, source)) = model {
        s.engine
            .set_family_model(&person.id, Some((alias, source)))?;
    }
    if let Some(spaces) = &s.spaces {
        spaces.start(&person.id).map_err(|e| ApiError(500, e))?;
    }
    let pairing = pairing_offer(&s, &person.id).await?;
    let mut out = person_json(&person);
    out["pairing"] = pairing;
    Ok((StatusCode::CREATED, Json(json!({ "person": out }))))
}

/// `PUT /v1/people/{id}/model` `{"alias": "…"}`: the model a family member's Kip answers with,
/// under the same rule as `add_person`'s. `{"alias": null}` lets Kip pick one again.
async fn set_person_model(
    State(s): State<DeviceState>,
    caller: CallerExt,
    Path(id): Path<String>,
    body: Bytes,
) -> Api {
    if !manages_people(&caller) {
        return Err(owner_only());
    }
    if id == crate::people::OWNER || !s.people.exists(&id) {
        return Err(ApiError(404, format!("no person {id}")));
    }
    let v = parse_body(&body)?;
    let model = match &v["alias"] {
        Value::String(a) => Some((a.as_str(), s.engine.family_choosable(a).await?)),
        Value::Null if v.get("alias").is_some() => None,
        _ => return Err(ApiError(400, "`alias` is a model, or null".into())),
    };
    s.engine.set_family_model(&id, model)?;
    let (mut each, _) = s.engine.family_models(&[&id]).await;
    ok(json!({ "model": each.remove(0) }))
}

async fn rename_person(
    State(s): State<DeviceState>,
    caller: CallerExt,
    Path(id): Path<String>,
    body: Bytes,
) -> Api {
    if !manages_people(&caller) {
        return Err(owner_only());
    }
    let v = parse_body(&body)?;
    match s
        .people
        .rename(&id, v["name"].as_str().unwrap_or(""))
        .map_err(|e| ApiError(400, e))?
    {
        Some(p) => ok(json!({ "person": person_json(&p) })),
        None => Err(ApiError(404, format!("no person {id}"))),
    }
}

/// `DELETE /v1/people/{id}`: their devices stop working at once, their space stops, and their
/// plans are signed out on this Mac (`plans`). Their
/// conversations, memory and files stay on the Mac, in their space's folder.
async fn remove_person(
    State(s): State<DeviceState>,
    caller: CallerExt,
    Path(id): Path<String>,
) -> Response {
    if !manages_people(&caller) {
        return owner_only().into_response();
    }
    if id == crate::people::OWNER {
        return ApiError(409, "the Mac's owner can't be removed".into()).into_response();
    }
    if !s.people.exists(&id) {
        return ApiError(404, format!("no person {id}")).into_response();
    }
    if let Err(e) = s.devices.remove_person(&id) {
        return ApiError(500, e).into_response();
    }
    if let Some(spaces) = &s.spaces {
        spaces.stop(&id);
    }
    // Before the name goes: if this fails they are still listed, to be removed again.
    if let Err(e) = s.engine.forget_plans_of(&id).await {
        return ApiError(e.0, e.1).into_response();
    }
    match s.people.remove(&id) {
        Ok(true) => {}
        Ok(false) => return ApiError(404, format!("no person {id}")).into_response(),
        Err(e) => return ApiError(500, e).into_response(),
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /v1/people/{id}/pairing`: a pairing code whose device lands in that person's space.
async fn person_pairing_code(
    State(s): State<DeviceState>,
    caller: CallerExt,
    Path(id): Path<String>,
) -> Api {
    if !manages_people(&caller) {
        return Err(owner_only());
    }
    if !s.people.exists(&id) {
        return Err(ApiError(404, format!("no person {id}")));
    }
    Ok((StatusCode::CREATED, Json(pairing_offer(&s, &id).await?)))
}

/// `{code, expires, url, link}` (or the `problem`) for a new code in `person`'s space, and
/// `local_url` when the listener is on this Mac's loopback, for Kip in another Mac login.
async fn pairing_offer(s: &DeviceState, person: &str) -> Result<Value, ApiError> {
    let code = s
        .devices
        .new_code_for(person)
        .map_err(|e| ApiError(500, e))?;
    offer_json(s, person, code).await
}

async fn offer_json(
    s: &DeviceState,
    person: &str,
    code: crate::devices::PairingCode,
) -> Result<Value, ApiError> {
    let expires = jiff::Timestamp::from_second(code.expires as i64)
        .map(|t| t.to_string())
        .unwrap_or_default();
    let mut out = json!({ "code": code.code, "expires": expires, "person": person });
    let fields = pairing_fields(s.reach.url().await, s.reach.port(), &code.code);
    if let (Some(o), Value::Object(f)) = (out.as_object_mut(), fields) {
        o.extend(f);
    }
    if let Some(a) = s.reach.addr.filter(|a| a.ip().is_loopback()) {
        out["local_url"] = json!(crate::remote::Remote::base_url(a));
    }
    Ok(out)
}

/// `GET /v1/devices/this-mac`: where Kip on the Mac that runs planloopd signs coding agents
/// in. That door listens on 127.0.0.1 only, so a phone can't reach it, even through a proxy in
/// front of the network listener. Admin devices only, like every device route.
async fn this_mac(State(s): State<DeviceState>) -> Api {
    ok(json!({ "sign_in_url": s.door.get() }))
}

/// `POST /v1/pair`: a one-time pairing code for a new device's token. Needs no token itself.
fn pair_router(state: DeviceState) -> Router {
    Router::new()
        .route("/v1/pair", post(pair))
        .with_state(state)
}

/// Each device says whether it's the one asking (`current`), so an app can offer to remove
/// every device but itself. On the socket no device is asking.
async fn list_devices(
    State(s): State<DeviceState>,
    caller: Option<axum::Extension<crate::devices::Caller>>,
) -> Api {
    let list = s.devices.list().map_err(|e| ApiError(500, e))?;
    // The owner's Mac sees everyone's devices; anyone else sees only their own.
    let all = is_owner_mac(&caller);
    let person = person_of(&caller);
    let me = caller.map(|c| c.0.id);
    let list: Vec<Value> = list
        .iter()
        .filter(|d| all || d.person == person)
        .map(|d| {
            let mut v = crate::devices::device_json(d);
            v["current"] = json!(me.as_deref() == Some(d.id.as_str()));
            v
        })
        .collect();
    ok(json!({ "devices": list }))
}

/// Body optional: `{"person": "p_…"}` from the owner's Mac pairs a device into that person's
/// space. Anyone else's code is always for their own space. `{"admin": true}` from the owner's
/// Mac pairs another admin device: Kip in the own Mac login of the person who set Kip up, when
/// Kip runs in a Mac login of its own.
async fn new_pairing_code(State(s): State<DeviceState>, caller: CallerExt, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    if v["admin"].as_bool() == Some(true) {
        if !is_owner_mac(&caller) {
            return Err(owner_only());
        }
        let code = s.devices.new_admin_code().map_err(|e| ApiError(500, e))?;
        let mut out = offer_json(&s, crate::people::OWNER, code).await?;
        out["admin"] = json!(true);
        return Ok((StatusCode::CREATED, Json(out)));
    }
    let person = match v["person"].as_str() {
        Some(p) if is_owner_mac(&caller) => {
            if !s.people.exists(p) {
                return Err(ApiError(404, format!("no person {p}")));
            }
            p.to_string()
        }
        _ => person_of(&caller),
    };
    Ok((StatusCode::CREATED, Json(pairing_offer(&s, &person).await?)))
}

/// `POST /v1/devices/pairing/tailscale`: has Tailscale serve the network listener's loopback
/// port (`tailscale serve --bg <port>`), so phones on the tailnet can reach it. Only when
/// Tailscale runs with HTTPS and serves nothing for this port yet; it never turns on Funnel.
/// Answers `{url}`, or `409` with the `problem` that stands in the way.
async fn serve_with_tailscale(State(s): State<DeviceState>, body: Bytes) -> Response {
    if let Err(e) = parse_body(&body) {
        return e.into_response();
    }
    use crate::tailscale::Problem;
    let Some(addr) = s.reach.addr.filter(|a| a.ip().is_loopback()) else {
        return problem_response(Problem::NoListener, s.reach.port());
    };
    if s.reach.public_url.is_some() {
        return ApiError(
            409,
            "PLANLOOP_PUBLIC_URL already names the address devices use".into(),
        )
        .into_response();
    }
    match s.reach.tailscale.serve(addr.port()).await {
        Ok(url) => Json(json!({ "url": url })).into_response(),
        Err(p) => problem_response(p, addr.port()),
    }
}

fn problem_response(p: crate::tailscale::Problem, port: u16) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": p.message(port),
            "code": p.code(),
            "problem": {"code": p.code(), "message": p.message(port)},
        })),
    )
        .into_response()
}

async fn remove_device(
    State(s): State<DeviceState>,
    caller: CallerExt,
    Path(id): Path<String>,
) -> Response {
    if !is_owner_mac(&caller) {
        let person = person_of(&caller);
        let theirs = s
            .devices
            .list()
            .map(|l| l.iter().any(|d| d.id == id && d.person == person))
            .unwrap_or(false);
        if !theirs {
            return ApiError(404, format!("no paired device {id}")).into_response();
        }
    }
    match s.devices.remove(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => ApiError(404, format!("no paired device {id}")).into_response(),
        Err(e) => ApiError(500, e).into_response(),
    }
}

async fn pair(State(s): State<DeviceState>, body: Bytes) -> Response {
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let code = v["code"].as_str().unwrap_or("");
    let name = v["name"].as_str().unwrap_or("");
    match s.devices.redeem_for(code, name, v["install"].as_str()) {
        Ok(Some(new)) => (
            StatusCode::CREATED,
            Json(json!({
                "device": crate::devices::device_json(&new.device),
                "token": new.token,
            })),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "that pairing code is wrong, used or out of date; make a new one",
                "code": "bad_code",
            })),
        )
            .into_response(),
        Err(e) => ApiError(500, e).into_response(),
    }
}

pub struct ServeOptions {
    pub paths: Paths,
    /// The user's home, used only to refuse a PLANLOOP_HOME inside `~/.exeat`.
    pub home: Option<PathBuf>,
}

/// A bound network listener (see `remote`). Requests on it need a paired device's token.
pub struct RemoteListener {
    pub listener: tokio::net::TcpListener,
    /// `PLANLOOP_PUBLIC_URL`, the address pairing links point at instead of the bound one.
    pub public_url: Option<String>,
    /// The Tailscale CLI that finds the https address in front of a loopback listener.
    pub tailscale: crate::tailscale::Tailscale,
}

/// Bind the socket and serve until `shutdown` resolves. Removes the socket on exit.
pub async fn serve(
    opts: ServeOptions,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    serve_with(opts, None, shutdown).await
}

/// `serve`, plus the same routes on `remote` (behind paired devices' tokens) when it is given.
pub async fn serve_with(
    opts: ServeOptions,
    remote: Option<RemoteListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let paths = opts.paths;
    if let Some(home) = &opts.home {
        let exeat = home.join(".exeat");
        let root = paths
            .home
            .canonicalize()
            .unwrap_or_else(|_| paths.home.clone());
        if root.starts_with(&exeat)
            || root.starts_with(exeat.canonicalize().unwrap_or(exeat.clone()))
        {
            return Err(format!(
                "refusing to use {} as PLANLOOP_HOME: it is inside ~/.exeat",
                paths.home.display()
            ));
        }
    }
    let sock = paths.socket.clone();
    if sock.as_os_str().len() >= 104 {
        return Err(format!(
            "socket path is too long for a Unix socket ({} bytes): {}; set PLANLOOP_SOCKET",
            sock.as_os_str().len(),
            sock.display()
        ));
    }
    let run_dir = paths.socket_dir();
    let created = !run_dir.exists();
    std::fs::create_dir_all(&run_dir).map_err(|e| format!("{}: {e}", run_dir.display()))?;
    let ours = created
        || matches!(
            run_dir.file_name().and_then(|n| n.to_str()),
            Some("Planloop" | "planloop" | ".run")
        );
    if ours {
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", run_dir.display()))?;
    } else if let Ok(m) = std::fs::metadata(&run_dir) {
        if m.permissions().mode() & 0o077 != 0 {
            eprintln!(
                "planloopd: warning: {} is readable by others; the socket itself is 0600",
                run_dir.display()
            );
        }
    }
    if sock.exists() {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            return Err(format!(
                "another planloopd is already listening on {}",
                sock.display()
            ));
        }
        std::fs::remove_file(&sock).map_err(|e| format!("remove stale {}: {e}", sock.display()))?;
    }
    let engine = Engine::open_with_home(paths.clone(), opts.home)?;
    // The clock that fires reminders and scheduled tasks.
    tokio::spawn(engine.clone().run_clock());
    // Names and symbols for the conversations there already are, once the start is over.
    {
        let engine = engine.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            engine.tidy_list().await;
        });
    }
    // Create the socket 0600 from the start, so there is no window where it is open to other
    // users. The chmod below stays as belt-and-braces. See `bind_0600`: neither platform's way
    // disturbs files other threads create.
    let bound = bind_0600(&sock);
    let listener = bound.map_err(|e| format!("bind {}: {e}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", sock.display()))?;
    let _ = std::fs::write(paths.pid_file(), format!("{}\n", std::process::id()));
    eprintln!("planloopd: listening on {}", sock.display());

    // One stop signal for both listeners.
    let stop = tokio_util::sync::CancellationToken::new();
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            shutdown.await;
            stop.cancel();
        });
    }
    let devices = engine.devices.clone();
    let reach = remote
        .as_ref()
        .map(|r| Reach {
            addr: r.listener.local_addr().ok(),
            public_url: r.public_url.clone(),
            tailscale: r.tailscale.clone(),
        })
        .unwrap_or_default();
    // The owner's planloopd runs a space for everyone else on this Mac (`spaces`); a space's
    // own planloopd runs none.
    let people = Arc::new(crate::people::People::new(&paths));
    let spaces = (crate::spaces::this_person() == crate::people::OWNER).then(|| {
        let spaces = crate::spaces::Spaces::new(&paths);
        for p in people.list().unwrap_or_else(|e| {
            eprintln!("planloopd: {e}");
            vec![]
        }) {
            if let Err(e) = spaces.start(&p.id) {
                eprintln!("planloopd: {}'s space: {e}", p.name);
            }
        }
        spaces
    });
    let dev_state = DeviceState {
        engine: engine.clone(),
        people: people.clone(),
        spaces: spaces.clone(),
        devices: devices.clone(),
        reach,
        door: Arc::new(std::sync::OnceLock::new()),
    };
    let net = remote.map(|r| {
        let addr = r.listener.local_addr().ok();
        if let Some(a) = addr {
            eprintln!(
                "planloopd: also listening on {} (paired devices; `planloopd --pair` makes a pairing link)",
                crate::remote::Remote::base_url(a)
            );
        }
        let protected = router(engine.clone())
            .merge(device_router(dev_state.clone()))
            .merge(connections_router())
            .merge(crate::preview::router(engine.clone()))
            .merge(crate::shop::router(engine.clone()))
            .merge(crate::macs::router(engine.clone()))
            .layer(axum::middleware::from_fn_with_state(
                spaces.clone(),
                forward_to_space,
            ))
            .layer(axum::middleware::from_fn_with_state(
                devices.clone(),
                crate::remote::require_device,
            ));
        let app = pair_router(dev_state.clone())
            .merge(crate::preview::share_router(engine.clone()))
            .merge(protected);
        let stop = stop.clone();
        // The sign-in door: the same admin token, on loopback only.
        match std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| {
            l.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(l)
        }) {
            Ok(door) => {
                if let Ok(addr) = door.local_addr() {
                    let _ = dev_state.door.set(crate::remote::Remote::base_url(addr));
                }
                let doors = sign_in_routes(engine.clone()).layer(
                    axum::middleware::from_fn_with_state(
                        devices.clone(),
                        crate::remote::require_admin_device,
                    ),
                );
                let stop = stop.clone();
                tokio::spawn(async move {
                    let _ = axum::serve(door, doors)
                        .with_graceful_shutdown(async move { stop.cancelled().await })
                        .await;
                });
            }
            Err(e) => eprintln!("planloopd: no sign-in door for Kip on this Mac: {e}"),
        }
        tokio::spawn(async move {
            axum::serve(r.listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
        })
    });

    let e2 = engine.clone();
    let e3 = engine.clone();
    let stop2 = stop.clone();
    let socket_app = router(engine.clone())
        .merge(device_router(dev_state.clone()))
        .merge(connections_router())
        .merge(crate::preview::router(engine.clone()))
        .merge(crate::shop::router(engine.clone()))
        .merge(crate::macs::router(engine.clone()))
        .merge(crate::preview::share_router(engine))
        .merge(pair_router(dev_state));
    let result = axum::serve(listener, socket_app)
        .with_graceful_shutdown(async move {
            stop2.cancelled().await;
            e2.shutdown_runs().await;
        })
        .await;
    // If the socket server ended on its own (an error), take the network listener down too,
    // and end its event streams, which would otherwise keep it open.
    stop.cancel();
    e3.shutdown.cancel();
    if let Some(spaces) = &spaces {
        spaces.stop_all();
    }
    if let Some(net) = net {
        if let Ok(Err(e)) = net.await {
            eprintln!("planloopd: network listener: {e}");
        }
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(paths.pid_file());
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod bind_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn private_dir_bind_is_0600_and_connectable() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("p.sock");
        let _l = super::bind_via_private_dir(&sock).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        assert_eq!(
            names(d.path()),
            ["p.sock"],
            "temporary bind files left behind"
        );
    }

    #[tokio::test]
    async fn short_socket_names_do_not_touch_other_files() {
        // Regression: the removed sibling temp file collided with existing files and deleted them.
        for name in ["s", "xy"] {
            let d = tempfile::tempdir().unwrap();
            let mut preexisting = Vec::new();
            for c in "0123456789ABCDEFGHJKMNPQRSTVWXYZ".chars() {
                let p = d.path().join(format!(".{c}"));
                std::fs::write(&p, "keep").unwrap();
                preexisting.push(p);
            }
            for n in [".a", ".b", ".0", ".Z"] {
                std::fs::write(d.path().join(n), "keep").unwrap();
            }
            let before = names(d.path());
            let sock = d.path().join(name);
            let bound = super::bind_via_private_dir(&sock);
            for p in &preexisting {
                assert!(p.exists(), "{name}: {} was deleted", p.display());
            }
            // Either it bound inside a private dir, or it failed; never a sibling file.
            if bound.is_ok() {
                assert!(
                    std::os::unix::net::UnixStream::connect(&sock).is_ok(),
                    "{name}"
                );
            }
            let mut expect = before.clone();
            if sock.exists() {
                expect.push(name.to_string());
                expect.sort();
            }
            assert_eq!(names(d.path()), expect, "{name}: directory changed");
        }
    }

    #[tokio::test]
    async fn too_long_temporary_path_fails_clearly() {
        let d = tempfile::tempdir().unwrap();
        // Make the parent long enough that "<parent>/.bXXXX/s" passes 103 bytes while a
        // one-byte socket name stays under the limit.
        let mut parent = d.path().to_path_buf();
        while parent.as_os_str().len() + 11 <= 100 {
            parent = parent.join("dddddddddd");
        }
        let pad = 98usize.saturating_sub(parent.as_os_str().len());
        if pad > 0 {
            parent = parent.join("d".repeat(pad));
        }
        std::fs::create_dir_all(&parent).unwrap();
        let sock = parent.join("s");
        assert!(sock.as_os_str().len() < 104);
        assert!(parent.join(".bXXXX/s").as_os_str().len() >= 104);
        std::fs::write(parent.join(".A"), "keep").unwrap();
        let before = names(&parent);
        let err = super::bind_via_private_dir(&sock).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("too long"), "{err}");
        assert_eq!(names(&parent), before, "directory changed");
    }

    #[tokio::test]
    async fn existing_socket_is_not_replaced() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("p.sock");
        let first = UnixListener::bind(&sock).unwrap();
        let err = super::bind_via_private_dir(&sock).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        // The first listener's socket is still the one at the socket path.
        let client = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        first.set_nonblocking(true).unwrap();
        assert!(first.accept().is_ok(), "original socket was replaced");
        drop(client);
        assert_eq!(
            names(d.path()),
            ["p.sock"],
            "temporary bind files left behind"
        );
    }

    fn dead_socket(path: &std::path::Path) {
        drop(UnixListener::bind(path).unwrap());
    }

    #[tokio::test]
    async fn leftover_bind_dir_from_a_crash_is_removed() {
        let d = tempfile::tempdir().unwrap();
        // Crashed after bind: a dead socket inside .bXXXX.
        let dead = d.path().join(".bDEAD");
        std::fs::create_dir(&dead).unwrap();
        dead_socket(&dead.join("s"));
        // 0.1.0 used 8 characters.
        let old = d.path().join(".b0DSTY1EZ");
        std::fs::create_dir(&old).unwrap();
        dead_socket(&old.join("s"));
        // A bind in progress elsewhere: its socket still accepts connections, so keep it.
        let live = d.path().join(".b11VE");
        std::fs::create_dir(&live).unwrap();
        let _live_listener = UnixListener::bind(live.join("s")).unwrap();
        // Empty: may be a bind that has not bound yet, so keep it.
        std::fs::create_dir(d.path().join(".bEMPT")).unwrap();
        // Not our format: lowercase, non-Crockford letters, wrong length, a plain file.
        for n in ["._dead", ".blo12", ".buuuu", ".bXY", ".bABCDE"] {
            std::fs::create_dir(d.path().join(n)).unwrap();
            dead_socket(&d.path().join(n).join("s"));
        }
        std::fs::write(d.path().join(".bF11E"), "x").unwrap();
        // Our format, but "s" is a regular file: keep both.
        std::fs::create_dir(d.path().join(".bREGF")).unwrap();
        std::fs::write(d.path().join(".bREGF/s"), "x").unwrap();

        let sock = d.path().join("p.sock");
        let _l = super::bind_via_private_dir(&sock).unwrap();
        assert!(!dead.exists(), "dead leftover kept");
        assert!(!old.exists(), "0.1.0 leftover kept");
        assert!(live.join("s").exists(), "in-progress bind removed");
        assert!(d.path().join(".bEMPT").exists(), "empty dir removed");
        for n in ["._dead", ".blo12", ".buuuu", ".bXY", ".bABCDE"] {
            assert!(d.path().join(n).join("s").exists(), "{n} removed");
        }
        assert!(d.path().join(".bF11E").exists());
        assert!(d.path().join(".bREGF/s").exists(), "regular file s removed");
    }

    #[tokio::test]
    async fn concurrent_cleanup_is_harmless() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let dir = d.path().join(format!(".b{:04}", i));
            std::fs::create_dir(&dir).unwrap();
            dead_socket(&dir.join("s"));
        }
        let parent = d.path().to_path_buf();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let p = parent.clone();
                std::thread::spawn(move || super::remove_leftover_bind_dirs(&p))
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(names(d.path()).is_empty(), "{:?}", names(d.path()));
    }
}

#[cfg(test)]
mod connection_route_tests {
    use super::connection_route;

    #[test]
    fn only_known_connection_routes_pass_and_some_are_for_the_mac() {
        assert_eq!(connection_route("GET", "/v1/connections"), Some(false));
        assert_eq!(
            connection_route("GET", "/v1/connections/google"),
            Some(false)
        );
        assert_eq!(
            connection_route("POST", "/v1/connections/google/sign-in"),
            Some(false)
        );
        assert_eq!(
            connection_route("POST", "/v1/connections/google/sign-in/finish"),
            Some(false)
        );
        assert_eq!(
            connection_route("DELETE", "/v1/connections/google"),
            Some(true)
        );
        assert_eq!(
            connection_route("POST", "/v1/connections/google/egress"),
            None
        );
        assert_eq!(
            connection_route("POST", "/v1/connections/github/sign-in"),
            Some(false)
        );
        assert_eq!(
            connection_route(
                "POST",
                "/v1/connections/github/pulls/shipyard-media/kip/12/merge"
            ),
            Some(false)
        );
        assert_eq!(
            connection_route("DELETE", "/v1/connections/github"),
            Some(true)
        );
        assert_eq!(
            connection_route("POST", "/v1/connections/github/clone"),
            Some(true)
        );
        assert_eq!(
            connection_route("GET", "/v1/connections/github/pulls/o/../12"),
            None
        );
        assert_eq!(
            connection_route("GET", "/v1/connections/github/pulls/o/r/x"),
            None
        );
        assert_eq!(connection_route("POST", "/v1/connections/cloudflare"), None);
        assert_eq!(connection_route("GET", "/v1/connections/mcp"), Some(false));
        assert!(super::is_connector_list("/v1/connections/mcp/"));
        assert!(super::is_connector_list("//v1/connections/mcp"));
        assert!(!super::is_connector_list("/v1/connections/github"));
        assert!(super::is_connector_list("/v1/connections/mcp/shop/sign-in"));
        assert!(!super::is_connector_list("/v1/connections/mcpx"));
        for method in ["PUT", "POST"] {
            assert_eq!(connection_route(method, "/v1/connections/mcp/shop"), None);
        }
        for (method, path) in [
            ("DELETE", "/v1/connections/mcp/notion"),
            ("POST", "/v1/connections/mcp/notion/sign-in"),
            ("DELETE", "/v1/connections/mcp/notion/sign-in"),
            ("POST", "/v1/connections/mcp/notion/sign-in/finish"),
        ] {
            assert_eq!(connection_route(method, path), Some(false), "{path}");
        }
        for path in [
            "/v1/connections/mcp/../github/sign-in/finish",
            "/v1/connections/mcp/a%2Fb/sign-in",
            "/v1/connections/mcp/notion/sign-in/finish/x",
        ] {
            assert_eq!(connection_route("POST", path), None, "{path}");
        }
        let page = super::connector_list(&serde_json::json!({
            "servers": [{"name": "notion", "title": "Notion", "url": "https://mcp.notion.com/mcp", "signed_in": true}],
            "services": [{"id": "linear", "title": "Linear", "about": "Issues", "host": "mcp.linear.app", "url": "https://x.example/?k=1"}],
            "sign_in": {"auth_url": "https://auth.example/?state=s", "verifier": "never"},
        }));
        assert_eq!(page["servers"][0]["signed_in"], true);
        assert_eq!(page["servers"][0]["title"], "Notion");
        assert_eq!(page["services"][0]["id"], "linear");
        assert!(page["services"][0].get("url").is_none());
        assert_eq!(page["sign_in"]["auth_url"], "https://auth.example/?state=s");
        assert!(!page.to_string().contains("never"));
        let listed = super::connector_list(&serde_json::json!({"servers": [
            {"name": "shop", "url": "https://mcp.shop.example/mcp?key=abc", "host": "mcp.shop.example", "has_token": true, "added": "2026-12-22"},
            {"name": "old", "url": "https://old.example/k/secret"}
        ]}));
        assert!(!listed.to_string().contains("abc") && !listed.to_string().contains("secret"));
        assert_eq!(listed["servers"][0]["host"], "mcp.shop.example");
        assert_eq!(listed["servers"][1]["host"], "old.example");
        assert!(listed.get("services").is_none() && listed.get("sign_in").is_none());
        assert_eq!(
            connection_route("PUT", "/v1/connections/github/pulls/o/r/1/merge"),
            None
        );
    }
}
