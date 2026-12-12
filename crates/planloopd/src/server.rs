//! HTTP/1.1 + JSON + SSE on the 0600 Unix socket. Conventions follow exeat's API:
//! JSON bodies, `{"error":"..."}` on any non-2xx, SSE events as one JSON object per `data:` line.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::{json, Value};
use tokio::net::UnixListener;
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
    let parent = sock.parent().unwrap_or(std::path::Path::new("."));
    let name = sock.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "socket path has no file name",
        )
    })?;
    remove_leftover_bind_dirs(parent);
    // The temporary path must be no longer than the socket path, which serve() already checked
    // against the 104-byte sun_path limit. "<parent>/.bXXXX/s" adds 3 bytes over "<parent>/",
    // so it fits whenever the socket file name is at least 3 bytes; otherwise bind a sibling
    // file named ".<id>", which is never longer than the socket path.
    let id = ulid::Ulid::new().to_string();
    let tmp = if name.len() >= 3 {
        let dir = parent.join(format!(".b{}", &id[id.len() - 4..]));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        dir.join("s")
    } else {
        parent.join(format!(".{}", &id[id.len() - name.len()..]))
    };
    let result = (|| {
        let listener = UnixListener::bind(&tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        // hard_link fails with AlreadyExists if the socket path exists, so a socket another
        // daemon created meanwhile is never replaced (rename would replace it).
        std::fs::hard_link(&tmp, sock)?;
        Ok(listener)
    })();
    let _ = std::fs::remove_file(&tmp);
    if let Some(dir) = tmp.parent() {
        if dir != parent {
            let _ = std::fs::remove_dir(dir);
        }
    }
    result
}

/// Removes ".bXXXX" directories (and the socket inside) left by a crash between bind and
/// cleanup, and ".bXXXXXXXX" ones left by 0.1.0 builds. A directory whose socket still accepts connections belongs to a bind in progress
/// and is kept.
fn remove_leftover_bind_dirs(parent: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_bind_dir = (name.len() == 6 || name.len() == 10)
            && name.starts_with(".b")
            && name[2..].chars().all(|c| c.is_ascii_alphanumeric())
            && entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_bind_dir {
            continue;
        }
        let dir = entry.path();
        let tmp = dir.join("s");
        if std::os::unix::net::UnixStream::connect(&tmp).is_ok() {
            continue;
        }
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir(&dir);
    }
}

use crate::engine::{ApiError, Engine};
use crate::paths::Paths;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (code, Json(json!({"error": self.1}))).into_response()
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

async fn create_conversation(State(e): State<Arc<Engine>>, body: Bytes) -> Api {
    parse_body(&body)?;
    Ok((StatusCode::CREATED, Json(e.create_conversation()?)))
}

async fn list_conversations(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_conversations()?)
}

async fn post_message(State(e): State<Arc<Engine>>, Path(conv): Path<String>, body: Bytes) -> Api {
    let v = parse_body(&body)?;
    let content = v["content"]
        .as_str()
        .ok_or_else(|| ApiError(400, "`content` (string) is required".into()))?;
    let alias = match &v["alias"] {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(ApiError(400, "`alias` must be a string".into())),
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(e.post_message(&conv, content, alias).await?),
    ))
}

async fn tools(State(e): State<Arc<Engine>>) -> Api {
    ok(e.tools().await?)
}

async fn models(State(e): State<Arc<Engine>>) -> Api {
    ok(e.models().await?)
}

async fn approvals(State(e): State<Arc<Engine>>) -> Api {
    ok(e.list_approvals().await)
}

async fn approve(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.decide_approval(&id, true).await?)
}

async fn deny(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> Api {
    ok(e.decide_approval(&id, false).await?)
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
        .route("/v1/conversations/{id}/messages", post(post_message))
        .route("/v1/tools", get(tools))
        .route("/v1/models", get(models))
        .route("/v1/approvals", get(approvals))
        .route("/v1/approvals/{id}/approve", post(approve))
        .route("/v1/approvals/{id}/deny", post(deny))
        .route("/v1/memory/search", get(memory_search))
        .route("/v1/runs/{id}", get(get_run))
        .route("/v1/runs/{id}/cancel", post(cancel_run))
        .route("/v1/events", get(events))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(engine)
}

pub struct ServeOptions {
    pub paths: Paths,
    /// The user's home, used only to refuse a PLANLOOP_HOME inside `~/.exeat`.
    pub home: Option<PathBuf>,
}

/// Bind the socket and serve until `shutdown` resolves. Removes the socket on exit.
pub async fn serve(
    opts: ServeOptions,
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
    let engine = Engine::open(paths.clone())?;
    // Create the socket 0600 from the start, so there is no window where it is open to other
    // users. The chmod below stays as belt-and-braces. See `bind_0600`: neither platform's way
    // disturbs files other threads create.
    let bound = bind_0600(&sock);
    let listener = bound.map_err(|e| format!("bind {}: {e}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", sock.display()))?;
    let _ = std::fs::write(paths.pid_file(), format!("{}\n", std::process::id()));
    eprintln!("planloopd: listening on {}", sock.display());

    let e2 = engine.clone();
    let result = axum::serve(listener, router(engine))
        .with_graceful_shutdown(async move {
            shutdown.await;
            e2.shutdown_runs().await;
        })
        .await;
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(paths.pid_file());
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod bind_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn leftovers(dir: &std::path::Path, keep: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !keep.contains(&n.as_str()))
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
        assert!(
            leftovers(d.path(), &["p.sock"]).is_empty(),
            "temporary bind files left behind"
        );
    }

    #[tokio::test]
    async fn short_socket_names_bind_too() {
        for name in ["s", "xy"] {
            let d = tempfile::tempdir().unwrap();
            let sock = d.path().join(name);
            let _l = super::bind_via_private_dir(&sock).unwrap();
            assert!(
                std::os::unix::net::UnixStream::connect(&sock).is_ok(),
                "{name}"
            );
            assert_eq!(
                std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(leftovers(d.path(), &[name]).is_empty(), "{name}: leftovers");
        }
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
        assert!(
            leftovers(d.path(), &["p.sock"]).is_empty(),
            "temporary bind files left behind"
        );
    }

    #[tokio::test]
    async fn leftover_bind_dir_from_a_crash_is_removed() {
        let d = tempfile::tempdir().unwrap();
        // Crashed after bind: a dead socket inside .bXXXX.
        let dead = d.path().join(".bDEAD");
        std::fs::create_dir(&dead).unwrap();
        drop(UnixListener::bind(dead.join("s")).unwrap());
        // Crashed before bind: empty .bXXXX.
        std::fs::create_dir(d.path().join(".bEMPT")).unwrap();
        // A bind in progress elsewhere: its socket still accepts connections, so keep it.
        let live = d.path().join(".bLIVE");
        std::fs::create_dir(&live).unwrap();
        let _live_listener = UnixListener::bind(live.join("s")).unwrap();
        // Not ours: leave it alone.
        std::fs::create_dir(d.path().join(".bXY")).unwrap();
        // 0.1.0 used 8 characters.
        let old = d.path().join(".bOLDSTYLE");
        std::fs::create_dir(&old).unwrap();

        let sock = d.path().join("p.sock");
        let _l = super::bind_via_private_dir(&sock).unwrap();
        assert!(!dead.exists(), "dead leftover kept");
        assert!(!d.path().join(".bEMPT").exists(), "empty leftover kept");
        assert!(live.join("s").exists(), "in-progress bind removed");
        assert!(d.path().join(".bXY").exists());
        assert!(!old.exists(), "0.1.0 leftover kept");
    }
}
