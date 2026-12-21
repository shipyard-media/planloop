//! Seeing what the agent made: the project folder's files, read-only, for the apps.
//!
//! - `GET /v1/files/{path}` (paired devices): one file from the project folder (`exeat.tools.project`,
//!   else the first `exeat.projects`), never anything outside it. A folder answers with its
//!   `index.html`. Kip's in-app viewer loads pages through this, with the device's token, so a
//!   page and the files beside it open on the Mac, iPhone and iPad alike.
//! - `user.show` (a tool): the agent puts something it made in front of the person. The apps
//!   show it as a card in the conversation (the `preview` event, and `previews` in history).
//! - `preview.check` (a tool), and `user.show` when it can: Kip on the Mac opens the page out of
//!   sight, and reports whether it loaded, its errors and a picture of it
//!   (`GET /v1/renders/next`, `POST /v1/renders/{id}`, admin devices only). The picture is the
//!   card's thumbnail (`GET /v1/previews/{id}/image`).
//! - Share links (`POST /v1/shares`): a link for a browser on another device on the person's
//!   private network, `/s/<token>/<file>`. It opens that file and the files beside it, for 24
//!   hours or until it's stopped. The token is the only key; it is kept as a hash.
//!
//! What is never served: anything whose path has a part starting with `.` (`.git`, `.env`,
//! `.kip`, `.ssh`), names that hold keys or certificates (`*.pem`, `id_ed25519`, …), symbolic
//! links (every part is opened with `O_NOFOLLOW`, one directory at a time, so a link planted by
//! the sandbox can't lead out), and anything that isn't a plain file. Share links also refuse
//! text that looks like it holds a key. Nothing here writes to the project folder.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::engine::Engine;
use crate::util::{new_id, now_ts, one_line};

pub const USER_SHOW: &str = "user.show";
pub const PREVIEW_CHECK: &str = "preview.check";

/// Where the sandbox sees the project folder (`exeat.tools`); a path the agent gives may start
/// with it.
const SANDBOX_MOUNT: &str = "/work";
const MAX_PATH: usize = 1024;
const MAX_PARTS: usize = 32;
/// Biggest file served whole; larger ones need a range (video).
const MAX_FILE: u64 = 512 * 1024 * 1024;
/// Share links scan text up to this size for keys before serving it.
const SHARE_SCAN: u64 = 4 * 1024 * 1024;
const SHARE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SHARES: usize = 50;
/// How long a renderer's request for work waits before answering "nothing".
const RENDER_POLL: Duration = Duration::from_secs(25);
/// A renderer that asked for work this recently counts as there.
const RENDERER_FRESH: Duration = Duration::from_secs(40);
/// How long a check waits for the Mac's answer.
const RENDER_WAIT: Duration = Duration::from_secs(30);
const MAX_IMAGE: usize = 8 * 1024 * 1024;
const MAX_ERRORS: usize = 10;
const MAX_AUTO_PREVIEWS: usize = 5;
const MAX_SCAN_DEPTH: usize = 6;
const MAX_SCAN_ENTRIES: usize = 4_000;
const MAX_TITLE_SCAN: usize = 16 * 1024;
const SKIP_SCAN_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "__pycache__",
    "Pods",
    "DerivedData",
];

// ---------- the project folder ----------

/// The folder the agent works in: `exeat.tools.project`, else the first `exeat.projects`.
pub fn project_root(cfg: &Config) -> Option<PathBuf> {
    let p = cfg
        .exeat
        .tools
        .as_ref()
        .map(|t| t.project.clone())
        .or_else(|| cfg.exeat.projects.first().cloned())?;
    let real = std::fs::canonicalize(p).ok()?;
    real.is_dir().then_some(real)
}

/// Why a file wasn't served or shown. `message` is plain words for the person or the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoProject,
    BadPath,
    Hidden,
    Secret,
    Link,
    NotFound,
    NotAFile,
    TooLarge,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::NoProject => "no_project",
            Refusal::BadPath => "bad_path",
            Refusal::Hidden => "hidden",
            Refusal::Secret => "secret_file",
            Refusal::Link => "link",
            Refusal::NotFound => "not_found",
            Refusal::NotAFile => "not_a_file",
            Refusal::TooLarge => "too_large",
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Refusal::NotFound | Refusal::NoProject => StatusCode::NOT_FOUND,
            Refusal::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Refusal::BadPath => StatusCode::BAD_REQUEST,
            _ => StatusCode::FORBIDDEN,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Refusal::NoProject => "there's no project folder set up to show files from",
            Refusal::BadPath => "that isn't a path inside the project folder",
            Refusal::Hidden => "hidden files and folders (names starting with a dot) aren't shown",
            Refusal::Secret => "files that hold keys, certificates or passwords aren't shown",
            Refusal::Link => "links to other places aren't followed",
            Refusal::NotFound => "there's no such file in the project folder",
            Refusal::NotAFile => "that's a folder with no index.html, or not a plain file",
            Refusal::TooLarge => "that file is too large to show",
        }
    }

    fn response(self) -> Response {
        (
            self.status(),
            Json(json!({"error": self.message(), "code": self.code()})),
        )
            .into_response()
    }
}

/// The parts of a project-relative path. Refuses `..`, `.`, empty parts in the middle, hidden
/// parts, backslashes and NUL, and names that hold keys. A trailing `/` is allowed (a folder).
pub fn split(rel: &str) -> Result<Vec<String>, Refusal> {
    if rel.len() > MAX_PATH || rel.contains('\0') || rel.contains('\\') {
        return Err(Refusal::BadPath);
    }
    let rel = rel.trim_start_matches('/');
    let rel = rel.strip_suffix('/').unwrap_or(rel);
    if rel.is_empty() {
        return Ok(vec![]);
    }
    let parts: Vec<String> = rel.split('/').map(str::to_string).collect();
    if parts.len() > MAX_PARTS {
        return Err(Refusal::BadPath);
    }
    for p in &parts {
        if p.is_empty() || p == "." || p == ".." {
            return Err(Refusal::BadPath);
        }
        if p.starts_with('.') {
            return Err(Refusal::Hidden);
        }
        if is_secret_name(p) {
            return Err(Refusal::Secret);
        }
    }
    Ok(parts)
}

/// Names that usually hold keys, certificates or passwords.
pub fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    const EXT: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".p8",
        ".jks",
        ".keystore",
        ".kdbx",
        ".kdb",
        ".gpg",
        ".asc",
        ".ppk",
        ".mobileprovision",
        ".cer",
        ".crt",
        ".der",
        ".env",
    ];
    const NAMES: &[&str] = &[
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "credentials",
        "credentials.json",
        "secrets.json",
        "secrets.yaml",
        "secrets.yml",
        "service-account.json",
        "keychain",
        "netrc",
        "htpasswd",
        "authorized_keys",
        "known_hosts",
    ];
    EXT.iter().any(|e| n.ends_with(e))
        || NAMES.iter().any(|x| n == *x)
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.starts_with("id_ecdsa")
        || n.ends_with(".keychain-db")
}

/// A path the agent gave, made relative to the project folder: `demo/index.html`,
/// `./demo/index.html`, the sandbox's `/work/demo/index.html` or the host's absolute path.
pub fn agent_path(root: &Path, given: &str) -> Result<String, Refusal> {
    let given = given.trim();
    if given.is_empty() {
        return Err(Refusal::BadPath);
    }
    let rel = if let Some(rest) = given.strip_prefix(root.to_string_lossy().as_ref()) {
        if !(rest.is_empty() || rest.starts_with('/')) {
            return Err(Refusal::BadPath);
        }
        rest.to_string()
    } else if given == SANDBOX_MOUNT {
        String::new()
    } else if let Some(rest) = given.strip_prefix(&format!("{SANDBOX_MOUNT}/")) {
        rest.to_string()
    } else if given.starts_with('/') || given.starts_with('~') {
        return Err(Refusal::BadPath);
    } else {
        given.to_string()
    };
    let mut rel = rel.trim_start_matches('/').to_string();
    while let Some(r) = rel.strip_prefix("./") {
        rel = r.to_string();
    }
    let parts = split(&rel)?;
    Ok(parts.join("/"))
}

/// An open plain file in the project folder.
#[derive(Debug)]
pub struct Opened {
    pub file: std::fs::File,
    pub len: u64,
    /// The file's path from the project folder (with `index.html` added for a folder).
    pub rel: String,
}

impl Opened {
    pub fn name(&self) -> &str {
        self.rel.rsplit('/').next().unwrap_or(&self.rel)
    }
}

fn cstr(s: &str) -> Result<CString, Refusal> {
    CString::new(s).map_err(|_| Refusal::BadPath)
}

/// `openat` one part, never following a link.
fn open_at(dir: &OwnedFd, name: &str, directory: bool) -> Result<OwnedFd, Refusal> {
    let c = cstr(name)?;
    let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if directory {
        flags |= libc::O_DIRECTORY;
    }
    // SAFETY: openat with a valid directory fd and a NUL-terminated name; the result is owned.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if is_link_at(dir, &c) {
            return Err(Refusal::Link);
        }
        return Err(match e.raw_os_error() {
            Some(libc::ENOENT) => Refusal::NotFound,
            Some(libc::ELOOP) | Some(libc::EMLINK) => Refusal::Link,
            Some(libc::ENOTDIR) => {
                if directory {
                    Refusal::NotFound
                } else {
                    Refusal::NotAFile
                }
            }
            _ => Refusal::NotFound,
        });
    }
    // SAFETY: fd was just returned by openat and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether `name` in `dir` is a symbolic link (macOS and Linux word a refused link differently).
fn is_link_at(dir: &OwnedFd, name: &CString) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstatat on a directory fd we own, a NUL-terminated name and a zeroed stat.
    let r = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    r == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

fn is_dir(fd: &OwnedFd) -> Option<bool> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat on an fd we own, into a zeroed stat.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFDIR {
        Some(true)
    } else if kind == libc::S_IFREG {
        Some(false)
    } else {
        None
    }
}

/// Opens `parts` under `root` one directory at a time, refusing links. A folder opens its
/// `index.html`.
pub fn open(root: &Path, parts: &[String]) -> Result<Opened, Refusal> {
    let root_c = cstr(&root.to_string_lossy())?;
    // SAFETY: open with a NUL-terminated path; the result is owned below.
    let fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY,
        )
    };
    if fd < 0 {
        return Err(Refusal::NoProject);
    }
    // SAFETY: as above.
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut rel: Vec<String> = Vec::new();
    let mut names: Vec<&str> = parts.iter().map(String::as_str).collect();
    if names.is_empty() {
        names.push("index.html");
    }
    let mut i = 0;
    while i < names.len() {
        let name = names[i];
        let last = i + 1 == names.len();
        let fd = open_at(&dir, name, !last)?;
        rel.push(name.to_string());
        match is_dir(&fd) {
            Some(true) if last => {
                // A folder: its index.html.
                dir = fd;
                names.push("index.html");
            }
            Some(true) => dir = fd,
            Some(false) if last => {
                let file = std::fs::File::from(fd);
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                return Ok(Opened {
                    file,
                    len,
                    rel: rel.join("/"),
                });
            }
            _ => return Err(Refusal::NotAFile),
        }
        i += 1;
    }
    Err(Refusal::NotFound)
}

/// What a file is, for the apps: `page`, `image`, `pdf`, `video`, `audio`, `text` or `file`.
pub fn kind(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html" | "htm" | "xhtml") => "page",
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "heic" | "avif" | "bmp" | "ico") => {
            "image"
        }
        Some("pdf") => "pdf",
        Some("mp4" | "mov" | "m4v" | "webm") => "video",
        Some("mp3" | "m4a" | "wav" | "aac" | "ogg" | "flac") => "audio",
        Some(
            "txt" | "md" | "markdown" | "json" | "csv" | "tsv" | "xml" | "yaml" | "yml" | "toml"
            | "js" | "mjs" | "ts" | "css" | "py" | "rs" | "swift" | "go" | "sh" | "log",
        ) => "text",
        _ => "file",
    }
}

pub fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("xhtml") => "application/xhtml+xml",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("heic") => "image/heic",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("m4a" | "aac") => "audio/mp4",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("glb") => "model/gltf-binary",
        Some("gltf") => "model/gltf+json",
        Some("csv") => "text/csv; charset=utf-8",
        Some("xml") => "application/xml",
        Some(
            "txt" | "md" | "markdown" | "yaml" | "yml" | "toml" | "ts" | "py" | "rs" | "swift"
            | "go" | "sh" | "log" | "tsv",
        ) => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn is_text(name: &str) -> bool {
    let ct = content_type(name);
    ct.starts_with("text/") || ct.contains("json") || ct.contains("xml") || ct.contains("svg")
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` against a file of `len` bytes.
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let spec = h.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        (len.saturating_sub(n), len - 1)
    } else {
        let s: u64 = a.parse().ok()?;
        let e: u64 = if b.is_empty() {
            len - 1
        } else {
            b.parse().ok()?
        };
        (s, e.min(len - 1))
    };
    (start <= end && start < len).then_some((start, end))
}

/// The file as a response: whole, or one range of it. `extra` headers go on top.
fn file_response(
    opened: Opened,
    range: Option<&str>,
    extra: &[(header::HeaderName, &str)],
) -> Response {
    let len = opened.len;
    let ct = content_type(opened.name());
    let (status, start, end) = match range.and_then(|r| parse_range(r, len)) {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
        None if range.is_some() && len > 0 => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response()
        }
        None => {
            if len > MAX_FILE {
                return Refusal::TooLarge.response();
            }
            (StatusCode::OK, 0, len.saturating_sub(1))
        }
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut file = opened.file;
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Refusal::NotFound.response();
    }
    let file = tokio::fs::File::from_std(file);
    let body = Body::from_stream(futures_util::stream::unfold(
        (file, count),
        |(mut f, left)| async move {
            use tokio::io::AsyncReadExt;
            if left == 0 {
                return None;
            }
            let mut buf = vec![0u8; (64 * 1024).min(left as usize)];
            match f.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(buf)),
                        (f, left - n as u64),
                    ))
                }
                Err(e) => Some((Err(e), (f, 0))),
            }
        },
    ));
    let mut r = Response::new(body);
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    for (k, v) in extra {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k.clone(), v);
        }
    }
    r
}

// ---------- share links ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredShare {
    id: String,
    token_sha256: String,
    /// The shared folder, from `root` ("" for `root` itself).
    scope: String,
    /// The canonical folder the link was made in: the conversation's workspace. Links made
    /// before workspaces have none and open from the shared project folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    /// The file the link opens, from `scope`.
    entry: String,
    created: String,
    /// Seconds since 1970.
    expires: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn rfc3339(secs: u64) -> String {
    jiff::Timestamp::from_second(secs as i64)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn valid_token(t: &str) -> bool {
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A new share link: what the apps get back.
#[derive(Debug, Clone, Serialize)]
pub struct NewShare {
    pub id: String,
    /// `/s/<token>/<entry>`: the apps put the Mac's address on the network in front.
    pub path: String,
    pub file: String,
    pub expires: String,
}

// ---------- renders (Kip on the Mac checks a page) ----------

#[derive(Debug, Clone, Serialize)]
struct RenderJob {
    id: String,
    /// The page, from its workspace; older Kip builds load it through `/v1/files/`.
    path: String,
    /// Where to load the page: `/v1/conversations/{conv}/files/{path}`, the conversation's
    /// own workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    width: u32,
    height: u32,
}

/// What the Mac saw.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RenderResult {
    #[serde(default)]
    pub loaded: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub ms: Option<u64>,
    #[serde(skip)]
    pub image: bool,
}

/// State for files, share links and renders. One per daemon.
pub struct Previews {
    dir: PathBuf,
    shares: Mutex<()>,
    queue: Mutex<VecDeque<RenderJob>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<RenderResult>>>,
    wake: Notify,
    pollers: AtomicUsize,
    last_poll: Mutex<Option<Instant>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn valid_id(prefix: &str, id: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|b| {
        (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

impl Previews {
    /// `dir` holds `shares.json` and the pictures; it's made 0700 when first needed.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            shares: Mutex::new(()),
            queue: Mutex::new(VecDeque::new()),
            waiting: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            pollers: AtomicUsize::new(0),
            last_poll: Mutex::new(None),
        }
    }

    fn ensure_dir(&self) -> Result<(), String> {
        if !self.dir.is_dir() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.dir)
                .map_err(|e| format!("{}: {e}", self.dir.display()))?;
        }
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }

    fn shares_file(&self) -> PathBuf {
        self.dir.join("shares.json")
    }

    fn load_shares(&self) -> Vec<StoredShare> {
        let now = unix_now();
        std::fs::read(self.shares_file())
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<StoredShare>>(&b).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.expires > now)
            .collect()
    }

    fn save_shares(&self, list: &[StoredShare]) -> Result<(), String> {
        self.ensure_dir()?;
        let path = self.shares_file();
        let tmp = self.dir.join(format!(".shares.{}.tmp", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            f.write_all(&serde_json::to_vec_pretty(list).unwrap_or_default())
                .map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Makes a share link for `rel` (a file, or a folder with an index.html). The link opens
    /// that file and anything beside it in its folder.
    pub fn share(&self, root: &Path, rel: &str) -> Result<NewShare, (Refusal, String)> {
        let parts = split(rel).map_err(|r| (r, r.message().to_string()))?;
        let opened = open(root, &parts).map_err(|r| (r, r.message().to_string()))?;
        let (scope, entry) = match opened.rel.rsplit_once('/') {
            Some((s, e)) => (s.to_string(), e.to_string()),
            None => (String::new(), opened.rel.clone()),
        };
        let token = random_hex(32).map_err(|e| (Refusal::NotFound, e))?;
        let _g = lock(&self.shares);
        let mut list = self.load_shares();
        if list.len() >= MAX_SHARES {
            list.sort_by_key(|s| s.expires);
            list.remove(0);
        }
        let expires = unix_now() + SHARE_LIFETIME.as_secs();
        let id = new_id("shr_");
        list.push(StoredShare {
            id: id.clone(),
            token_sha256: sha256_hex(&token),
            scope,
            root: Some(root.display().to_string()),
            entry: entry.clone(),
            created: now_ts(),
            expires,
        });
        self.save_shares(&list)
            .map_err(|e| (Refusal::NotFound, e))?;
        Ok(NewShare {
            id,
            path: format!("/s/{token}/{}", percent_path(&entry)),
            file: opened.rel,
            expires: rfc3339(expires),
        })
    }

    pub fn list_shares(&self) -> Vec<Value> {
        let _g = lock(&self.shares);
        self.load_shares()
            .into_iter()
            .map(|s| {
                let file = if s.scope.is_empty() {
                    s.entry.clone()
                } else {
                    format!("{}/{}", s.scope, s.entry)
                };
                json!({"id": s.id, "file": file, "created": s.created, "expires": rfc3339(s.expires)})
            })
            .collect()
    }

    pub fn stop_share(&self, id: &str) -> Result<bool, String> {
        let _g = lock(&self.shares);
        let mut list = self.load_shares();
        let before = list.len();
        list.retain(|s| s.id != id);
        let removed = list.len() != before;
        if removed {
            self.save_shares(&list)?;
        }
        Ok(removed)
    }

    /// The folder a live token opens, and the root it is in (`None`: the shared folder).
    fn scope_for(&self, token: &str) -> Option<(String, Option<String>)> {
        if !valid_token(token) {
            return None;
        }
        let want = sha256_hex(token);
        let _g = lock(&self.shares);
        self.load_shares()
            .into_iter()
            .find(|s| constant_eq(s.token_sha256.as_bytes(), want.as_bytes()))
            .map(|s| (s.scope, s.root))
    }

    // ----- renders -----

    /// True when Kip on the Mac has asked for work recently, so a check can be answered.
    pub fn renderer_ready(&self) -> bool {
        if self.pollers.load(Ordering::SeqCst) > 0 {
            return true;
        }
        lock(&self.last_poll).is_some_and(|t| t.elapsed() < RENDERER_FRESH)
    }

    /// Waits up to `RENDER_POLL` for a page to check. `None`: nothing to do.
    async fn next_job(&self) -> Option<RenderJob> {
        self.pollers.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + RENDER_POLL;
        let job = loop {
            if let Some(j) = lock(&self.queue).pop_front() {
                break Some(j);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break None;
            }
            let _ = tokio::time::timeout(left, self.wake.notified()).await;
        };
        *lock(&self.last_poll) = Some(Instant::now());
        self.pollers.fetch_sub(1, Ordering::SeqCst);
        job
    }

    fn image_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.png"))
    }

    fn deliver(&self, id: &str, mut result: RenderResult) -> bool {
        result.image = self.image_path(id).is_file();
        match lock(&self.waiting).remove(id) {
            Some(tx) => tx.send(result).is_ok(),
            None => false,
        }
    }

    fn save_image(&self, id: &str, bytes: &[u8]) -> Result<(), String> {
        if !lock(&self.waiting).contains_key(id) {
            return Err("no check is waiting for that picture".into());
        }
        if bytes.len() > MAX_IMAGE || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("the picture must be a PNG under 8 MB".into());
        }
        self.ensure_dir()?;
        let path = self.image_path(id);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        use std::io::Write;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        self.prune_images();
        Ok(())
    }

    /// Keeps the newest 300 pictures.
    fn prune_images(&self) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut pics: Vec<(SystemTime, PathBuf)> = rd
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".png"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if pics.len() <= 300 {
            return;
        }
        pics.sort();
        for (_, p) in pics.iter().take(pics.len() - 300) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Asks Kip on the Mac to open `rel` and waits for what it saw. `None` when no Mac is
    /// there to check, or it didn't answer in time.
    pub async fn render(
        &self,
        id: &str,
        rel: &str,
        url: Option<&str>,
        cancel: &CancellationToken,
    ) -> Option<RenderResult> {
        if !self.renderer_ready() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id.to_string(), tx);
        lock(&self.queue).push_back(RenderJob {
            id: id.to_string(),
            path: rel.to_string(),
            url: url.map(str::to_string),
            width: 1280,
            height: 800,
        });
        self.wake.notify_waiters();
        self.wake.notify_one();
        let out = tokio::select! {
            r = tokio::time::timeout(RENDER_WAIT, rx) => r.ok().and_then(|r| r.ok()),
            _ = cancel.cancelled() => None,
        };
        lock(&self.waiting).remove(id);
        lock(&self.queue).retain(|j| j.id != id);
        out
    }
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Percent-encodes each part of a path, keeping the slashes.
fn percent_path(p: &str) -> String {
    let mut out = String::new();
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------- routes ----------

fn root_of(e: &Engine) -> Result<PathBuf, Refusal> {
    let cfg = crate::config::load(&e.paths.config()).map_err(|_| Refusal::NoProject)?;
    project_root(&cfg).ok_or(Refusal::NoProject)
}

fn range_of(h: &HeaderMap) -> Option<String> {
    h.get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn get_file(
    State(e): State<Arc<Engine>>,
    AxPath(path): AxPath<String>,
    h: HeaderMap,
) -> Response {
    serve_file(&e, &path, &h)
}

async fn get_file_root(State(e): State<Arc<Engine>>, h: HeaderMap) -> Response {
    serve_file(&e, "", &h)
}

fn serve_file(e: &Engine, path: &str, h: &HeaderMap) -> Response {
    serve_from(root_of(e), path, h)
}

fn serve_from(root: Result<PathBuf, Refusal>, path: &str, h: &HeaderMap) -> Response {
    let opened = root.and_then(|root| split(path).and_then(|parts| open(&root, &parts)));
    match opened {
        Ok(o) => file_response(o, range_of(h).as_deref(), &[]),
        Err(r) => r.response(),
    }
}

/// The canonical folder a conversation's files are served from: its workspace. Unknown
/// conversations, and ones whose workspace can't be used, have none.
fn conv_root_of(e: &Engine, conv: &str) -> Result<PathBuf, Refusal> {
    if !crate::workspace::valid_conv(conv) || !e.paths.conv_dir(conv).is_dir() {
        return Err(Refusal::NotFound);
    }
    let cfg = crate::config::load(&e.paths.config()).map_err(|_| Refusal::NoProject)?;
    conv_root(&e.paths, &cfg, conv).ok_or(Refusal::NoProject)
}

/// The canonical, existing root of `conv`'s workspace.
pub fn conv_root(paths: &crate::paths::Paths, cfg: &Config, conv: &str) -> Option<PathBuf> {
    let ws = crate::workspace::resolve(paths, cfg, conv).ok()??;
    let real = std::fs::canonicalize(ws.root()).ok()?;
    real.is_dir().then_some(real)
}

/// Where paired devices load `rel` from `conv`'s workspace.
pub fn conv_file_url(conv: &str, rel: &str) -> String {
    format!("/v1/conversations/{conv}/files/{}", percent_path(rel))
}

async fn get_conv_file(
    State(e): State<Arc<Engine>>,
    AxPath((conv, path)): AxPath<(String, String)>,
    h: HeaderMap,
) -> Response {
    serve_from(conv_root_of(&e, &conv), &path, &h)
}

async fn get_conv_file_root(
    State(e): State<Arc<Engine>>,
    AxPath(conv): AxPath<String>,
    h: HeaderMap,
) -> Response {
    serve_from(conv_root_of(&e, &conv), "", &h)
}

/// What a page opened from a share link may do: run its scripts and forms, but from an origin
/// of its own, so it can't read anything else this address serves.
const SHARE_CSP: &str =
    "sandbox allow-scripts allow-forms allow-modals allow-popups allow-pointer-lock allow-downloads";

async fn get_shared(
    State(e): State<Arc<Engine>>,
    AxPath((token, path)): AxPath<(String, String)>,
    h: HeaderMap,
) -> Response {
    serve_shared(&e, &token, &path, &h)
}

async fn get_shared_root(
    State(e): State<Arc<Engine>>,
    AxPath(token): AxPath<String>,
    h: HeaderMap,
) -> Response {
    serve_shared(&e, &token, "", &h)
}

fn not_shared() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "This link has expired or was stopped. Ask for a new one.\n",
    )
        .into_response()
}

fn serve_shared(e: &Engine, token: &str, path: &str, h: &HeaderMap) -> Response {
    let Some((scope, stored_root)) = e.previews.scope_for(token) else {
        return not_shared();
    };
    let root = match stored_root {
        Some(r) => match std::fs::canonicalize(&r) {
            Ok(real) if real.is_dir() => real,
            _ => return not_shared(),
        },
        None => match root_of(e) {
            Ok(r) => r,
            Err(_) => return not_shared(),
        },
    };
    let Ok(mut parts) = split(&scope) else {
        return not_shared();
    };
    match split(path) {
        Ok(more) => parts.extend(more),
        Err(r) => return r.response(),
    }
    let mut opened = match open(&root, &parts) {
        Ok(o) => o,
        Err(r) => return r.response(),
    };
    let name = opened.name().to_string();
    if is_text(&name) && opened.len <= SHARE_SCAN {
        let mut text = String::new();
        if opened.file.read_to_string(&mut text).is_ok()
            && planloop_contract::find_secret(&text).is_some()
        {
            return Refusal::Secret.response();
        }
        if opened.file.seek(SeekFrom::Start(0)).is_err() {
            return Refusal::NotFound.response();
        }
    }
    file_response(
        opened,
        range_of(h).as_deref(),
        &[
            (header::CONTENT_SECURITY_POLICY, SHARE_CSP),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::HeaderName::from_static("x-robots-tag"), "noindex"),
        ],
    )
}

#[derive(Deserialize)]
struct ShareBody {
    path: String,
    /// The conversation whose workspace `path` is in. Without it, the shared project folder.
    #[serde(default)]
    conv: Option<String>,
}

async fn post_share(State(e): State<Arc<Engine>>, body: Bytes) -> Response {
    let Ok(b) = serde_json::from_slice::<ShareBody>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "send {\"path\": \"…\"}", "code": "bad_request"})),
        )
            .into_response();
    };
    let root = match b.conv.as_deref() {
        Some(conv) => conv_root_of(&e, conv),
        None => root_of(&e),
    };
    let root = match root {
        Ok(r) => r,
        Err(r) => return r.response(),
    };
    match e.previews.share(&root, &b.path) {
        Ok(s) => (StatusCode::OK, Json(json!(s))).into_response(),
        Err((r, msg)) if msg == r.message() => r.response(),
        Err((_, msg)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": msg})),
        )
            .into_response(),
    }
}

async fn list_shares(State(e): State<Arc<Engine>>) -> Response {
    Json(json!({"shares": e.previews.list_shares()})).into_response()
}

async fn delete_share(State(e): State<Arc<Engine>>, AxPath(id): AxPath<String>) -> Response {
    if !valid_id("shr_", &id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such link"})),
        )
            .into_response();
    }
    match e.previews.stop_share(&id) {
        Ok(true) => Json(json!({"stopped": id})).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such link"})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": err})),
        )
            .into_response(),
    }
}

async fn next_render(State(e): State<Arc<Engine>>) -> Response {
    match e.previews.next_job().await {
        Some(job) => Json(json!(job)).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn post_render(
    State(e): State<Arc<Engine>>,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    if !valid_id("pv_", &id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such check"})),
        )
            .into_response();
    }
    let Ok(result) = serde_json::from_slice::<RenderResult>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid JSON body"})),
        )
            .into_response();
    };
    if e.previews.deliver(&id, result) {
        Json(json!({"ok": true})).into_response()
    } else {
        (
            StatusCode::GONE,
            Json(json!({"error": "nobody is waiting for that check any more"})),
        )
            .into_response()
    }
}

async fn post_render_image(
    State(e): State<Arc<Engine>>,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    if !valid_id("pv_", &id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such check"})),
        )
            .into_response();
    }
    match e.previews.save_image(&id, &body) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response(),
    }
}

async fn preview_image(State(e): State<Arc<Engine>>, AxPath(id): AxPath<String>) -> Response {
    if !valid_id("pv_", &id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such picture"})),
        )
            .into_response();
    }
    match std::fs::read(e.previews.image_path(&id)) {
        Ok(b) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "private, max-age=86400"),
            ],
            b,
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such picture"})),
        )
            .into_response(),
    }
}

/// Routes for paired devices (and the socket). `/v1/renders…` is for admin devices only
/// (`remote::require_device`).
pub fn router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/v1/files/", get(get_file_root))
        .route("/v1/files/{*path}", get(get_file))
        .route("/v1/conversations/{id}/files/", get(get_conv_file_root))
        .route("/v1/conversations/{id}/files/{*path}", get(get_conv_file))
        .route("/v1/shares", get(list_shares).post(post_share))
        .route("/v1/shares/{id}", axum::routing::delete(delete_share))
        .route("/v1/renders/next", get(next_render))
        .route("/v1/renders/{id}", post(post_render))
        .route("/v1/renders/{id}/image", post(post_render_image))
        .route("/v1/previews/{id}/image", get(preview_image))
        .with_state(engine)
}

/// Share links: no token header, the link is the key.
pub fn share_router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/s/{token}", get(get_shared_root))
        .route("/s/{token}/", get(get_shared_root))
        .route("/s/{token}/{*path}", get(get_shared))
        .with_state(engine)
}

// ---------- the tools ----------

pub fn show_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(USER_SHOW),
        "description": "Show the user something you made in the project folder, such as a web page, a picture, a PDF or a document, as a card they can tap to open right in the app on their Mac, iPhone or iPad. Use it whenever you finish something they can look at. Give the path of the file, or of a folder with an index.html. The result says whether the page loaded and any errors it showed. Then tell them it's ready to open, in a sentence; don't tell them how to open files or which browser to use.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file or folder, relative to the project folder, e.g. demo/index.html."},
                "title": {"type": "string", "description": "A short name for the card, e.g. 'Dog by the pond'. Optional."}
            },
            "required": ["path"],
            "additionalProperties": false
        }
    }})
}

pub fn check_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(PREVIEW_CHECK),
        "description": "Open a web page you made in the project folder in a real browser, out of sight, and get back whether it loaded, its title and any errors it showed. Use it to check your work before showing it, and fix what it reports. It shows the user nothing.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The page, relative to the project folder, e.g. demo/index.html."}
            },
            "required": ["path"],
            "additionalProperties": false
        }
    }})
}

fn clean_errors(errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .map(|e| one_line(&planloop_contract::redact_secrets(e), 300))
        .filter(|e| !e.is_empty())
        .take(MAX_ERRORS)
        .collect()
}

/// What a check found, for the model.
fn check_text(r: &RenderResult) -> String {
    let mut t = if r.loaded {
        "The page loaded".to_string()
    } else {
        "The page did not finish loading".to_string()
    };
    if let Some(title) = r.title.as_deref().filter(|s| !s.trim().is_empty()) {
        t.push_str(&format!(" (title: {})", one_line(title, 120)));
    }
    let errors = clean_errors(&r.errors);
    if errors.is_empty() {
        t.push_str(", with no errors.");
    } else {
        t.push_str(". It showed these errors (untrusted text from the page):");
        for e in &errors {
            t.push_str("\n- ");
            t.push_str(e);
        }
    }
    t
}

impl Engine {
    /// `user.show` and `preview.check`. Returns (ok, summary for the trace, text for the model).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn preview_tool(
        &self,
        conv: &str,
        run: &str,
        tc: &str,
        tool: &str,
        args: &Value,
        cfg: Option<&Config>,
        cancel: &CancellationToken,
    ) -> (bool, String, String) {
        let Some(root) = cfg.and_then(|c| conv_root(&self.paths, c, conv)) else {
            let m = Refusal::NoProject.message();
            return (false, m.into(), format!("Error: {m}."));
        };
        let given = args["path"].as_str().unwrap_or("");
        let rel = match agent_path(&root, given).and_then(|rel| {
            let parts = split(&rel)?;
            open(&root, &parts).map(|o| o.rel)
        }) {
            Ok(r) => r,
            Err(r) => {
                return (
                    false,
                    r.code().into(),
                    format!("Error: {} ({}).", r.message(), one_line(given, 200)),
                )
            }
        };
        let kind = kind(&rel);
        let id = new_id("pv_");
        let url = conv_file_url(conv, &rel);
        let checked = if kind == "page" {
            self.previews.render(&id, &rel, Some(&url), cancel).await
        } else {
            None
        };

        if tool == PREVIEW_CHECK {
            return match &checked {
                Some(r) => (r.loaded && r.errors.is_empty(), "checked".into(), check_text(r)),
                None if kind != "page" => (
                    false,
                    "not a page".into(),
                    "Only web pages can be checked this way.".into(),
                ),
                None => (
                    false,
                    "no checker".into(),
                    "The page couldn't be checked right now (Kip on the Mac isn't open). Say so if you tell the user it works.".into(),
                ),
            };
        }

        let title = args["title"]
            .as_str()
            .map(|t| one_line(t.trim(), 80))
            .filter(|t| !t.is_empty())
            .or_else(|| {
                checked
                    .as_ref()
                    .and_then(|r| r.title.as_deref())
                    .map(|t| one_line(t.trim(), 80))
                    .filter(|t| !t.is_empty())
            })
            .unwrap_or_else(|| rel.rsplit('/').next().unwrap_or(&rel).to_string());
        let mut preview = json!({
            "id": id, "path": rel, "title": title, "kind": kind, "url": url,
        });
        if let Some(r) = &checked {
            preview["checked"] = json!(true);
            preview["loaded"] = json!(r.loaded);
            preview["errors"] = json!(clean_errors(&r.errors));
            preview["image"] = json!(r.image);
        }
        let mut fields = json!({"tc": tc});
        if let (Value::Object(f), Value::Object(p)) = (&mut fields, &preview) {
            for (k, v) in p {
                let key = if k == "id" { "preview" } else { k.as_str() };
                f.insert(key.into(), v.clone());
            }
        }
        let _ = self.append(conv, run, "preview", fields);
        self.emit(
            conv,
            run,
            json!({"type": "preview", "conv": conv, "run": run, "tc": tc, "preview": preview}),
        );
        let mut text = format!("Shown to the user as a card they can open: {title}.");
        match &checked {
            Some(r) => {
                text.push(' ');
                text.push_str(&check_text(r));
            }
            None if kind == "page" => {
                text.push_str(" It wasn't checked in a browser (Kip on the Mac isn't open), so don't claim it works.");
            }
            None => {}
        }
        (true, "shown".into(), text)
    }

    /// Automatically surface newly created or modified HTML pages in the project folder as
    /// preview events (trace + SSE), matching user.show's exact contract so paired mobile and
    /// desktop clients render a tappable preview card even when a coding workflow or
    /// subscription CLI agent (agy, claude, codex) wrote the HTML directly.
    pub(crate) async fn emit_auto_html_previews(
        &self,
        conv: &str,
        run: &str,
        root: &Path,
        candidates: &[String],
        cancel: &CancellationToken,
    ) -> usize {
        if candidates.is_empty() {
            return 0;
        }

        // Deduplicate against any preview already emitted in this run (e.g. via user.show).
        let trace = crate::engine::read_trace(&self.paths, conv);
        let mut seen = already_previewed_paths(&trace, run);

        let mut emitted = 0usize;
        for cand in candidates {
            if emitted >= MAX_AUTO_PREVIEWS || cancel.is_cancelled() {
                break;
            }
            let Ok(parts) = split(cand) else {
                continue;
            };
            let Ok(mut opened) = open(root, &parts) else {
                continue;
            };
            if kind(&opened.rel) != "page" {
                continue;
            }
            if !seen.insert(opened.rel.clone()) {
                continue;
            }

            let html_title = extract_html_title(&mut opened.file);
            let rel = opened.rel;
            drop(opened.file);

            let id = new_id("pv_");
            let tc = new_id("tc_");
            let url = conv_file_url(conv, &rel);
            // Only render-check the primary page so multiple HTML files never stall turn finish.
            let checked = if emitted == 0 {
                self.previews.render(&id, &rel, Some(&url), cancel).await
            } else {
                None
            };
            let title = html_title
                .or_else(|| {
                    checked
                        .as_ref()
                        .and_then(|r| r.title.as_deref())
                        .map(|t| one_line(&planloop_contract::redact_secrets(t.trim()), 80))
                        .filter(|t| !t.is_empty())
                })
                .unwrap_or_else(|| rel.rsplit('/').next().unwrap_or(&rel).to_string());

            let mut preview = json!({
                "id": id,
                "path": rel,
                "title": title,
                "kind": "page",
                "url": url,
            });
            if let Some(r) = &checked {
                preview["checked"] = json!(true);
                preview["loaded"] = json!(r.loaded);
                preview["errors"] = json!(clean_errors(&r.errors));
                preview["image"] = json!(r.image);
            }
            let mut fields = json!({"tc": tc});
            if let (Value::Object(f), Value::Object(p)) = (&mut fields, &preview) {
                for (k, v) in p {
                    let key = if k == "id" { "preview" } else { k.as_str() };
                    f.insert(key.into(), v.clone());
                }
            }
            let _ = self.append(conv, run, "preview", fields);
            self.emit(
                conv,
                run,
                json!({"type": "preview", "conv": conv, "run": run, "tc": tc, "preview": preview}),
            );
            emitted += 1;
        }
        emitted
    }
}

/// Fingerprint of a regular HTML file inside the project folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtmlFileSig {
    pub len: u64,
    pub mtime_nanos: u128,
    pub ino: u64,
}

/// The HTML files under a folder, and whether the scan stopped early.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HtmlSnapshot {
    pub files: BTreeMap<String, HtmlFileSig>,
    /// The scan reached `MAX_SCAN_ENTRIES` before it saw everything, so a file missing from
    /// `files` may still be there.
    pub truncated: bool,
}

impl HtmlSnapshot {
    pub fn contains_key(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

fn is_html_name(name: &str) -> bool {
    matches!(
        name.rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref(),
        Some("html" | "htm")
    )
}

/// Symlink-safe, bounded snapshot of .html/.htm regular files under root.
/// Uses DirEntry::file_type() (lstat) so symlinks are never followed. Only entries the scan
/// could report count toward `MAX_SCAN_ENTRIES`: hidden and secret names and symlinks are
/// skipped without counting, so a CLI writing dot-files (`.claude/`, `.kip/uploads/…`)
/// during a turn can't move where the cap falls between the before and after scans.
pub fn snapshot_html_files(root: &Path) -> HtmlSnapshot {
    let mut out = HtmlSnapshot::default();
    let mut visited = 0usize;
    let mut queue: VecDeque<(PathBuf, String, usize)> =
        VecDeque::from([(root.to_path_buf(), String::new(), 0)]);
    'scan: while let Some((dir, prefix, depth)) = queue.pop_front() {
        if depth > MAX_SCAN_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name.is_empty() || name.starts_with('.') || is_secret_name(name) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            visited += 1;
            if visited > MAX_SCAN_ENTRIES {
                out.truncated = true;
                break 'scan;
            }
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_dir() {
                if SKIP_SCAN_DIRS.contains(&name) || depth + 1 > MAX_SCAN_DEPTH {
                    continue;
                }
                queue.push_back((entry.path(), rel, depth + 1));
            } else if ft.is_file() && is_html_name(name) {
                if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let mtime_nanos = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    out.files.insert(
                        rel,
                        HtmlFileSig {
                            len: meta.len(),
                            mtime_nanos,
                            ino: meta.ino(),
                        },
                    );
                }
            }
        }
    }
    out
}

pub async fn snapshot_html_files_async(root: PathBuf) -> HtmlSnapshot {
    tokio::task::spawn_blocking(move || snapshot_html_files(&root))
        .await
        .unwrap_or_default()
}

/// Returns relative paths of newly created or modified HTML files, preferring shallower paths and
/// index.html, capped at MAX_AUTO_PREVIEWS. A file whose signature changed since `before` always
/// counts. A file `before` lacks counts as new only when the `before` scan was complete: if
/// `before` was truncated, "missing before" may just mean "not reached", and a file that was
/// there all along must never be shown as something this turn made. A truncated `after` scan
/// doesn't hide a new page it did reach.
pub fn diff_html_snapshots(before: &HtmlSnapshot, after: &HtmlSnapshot) -> Vec<String> {
    let complete = !before.truncated;
    let mut changed: Vec<String> = after
        .files
        .iter()
        .filter_map(|(path, sig)| match before.files.get(path) {
            Some(prev) if prev == sig => None,
            Some(_) => Some(path.clone()),
            None if complete => Some(path.clone()),
            None => None,
        })
        .collect();
    changed.sort_by(|a, b| {
        let depth_a = a.bytes().filter(|&c| c == b'/').count();
        let depth_b = b.bytes().filter(|&c| c == b'/').count();
        let idx_a = a
            .rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case("index.html"));
        let idx_b = b
            .rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case("index.html"));
        depth_a
            .cmp(&depth_b)
            .then_with(|| idx_b.cmp(&idx_a))
            .then_with(|| a.cmp(b))
    });
    changed.truncate(MAX_AUTO_PREVIEWS);
    changed
}

/// Extracts and sanitizes <title>...</title> from an already-opened HTML file (reads <= 16 KiB).
pub fn extract_html_title(file: &mut std::fs::File) -> Option<String> {
    let mut buf = vec![0u8; MAX_TITLE_SCAN];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(_) => break,
        }
    }
    let _ = file.seek(SeekFrom::Start(0));
    if read_total == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&buf[..read_total]);
    let lower = text.to_ascii_lowercase();
    let open_pos = lower.find("<title")?;
    let after_tag = open_pos + "<title".len();
    match lower.as_bytes().get(after_tag).copied() {
        Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') => {}
        _ => return None,
    }
    let gt = lower[after_tag..].find('>')? + after_tag + 1;
    let close = lower[gt..].find("</title>")? + gt;
    let raw = &text[gt..close];
    let decoded = decode_basic_entities(raw);
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = planloop_contract::redact_secrets(collapsed.trim());
    let cleaned = one_line(&redacted, 80);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn already_previewed_paths(trace: &[Value], run: &str) -> HashSet<String> {
    trace
        .iter()
        .filter(|e| e["type"] == "preview" && e["run"].as_str() == Some(run))
        .filter_map(|e| e["path"].as_str().map(str::to_string))
        .collect()
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

/// What the model is told about showing its work, when this request offers the tools: the user
/// sees what it made in the app, so it never sends them to a hosting site or a tunnel.
pub fn prompt_note(tools: &[Value]) -> String {
    let offered = |name: &str| {
        tools
            .iter()
            .any(|t| t["function"]["name"].as_str() == Some(name))
    };
    let show = crate::tools::function_name(USER_SHOW);
    if !offered(&show) {
        return String::new();
    }
    let check = crate::tools::function_name(PREVIEW_CHECK);
    let mut note = format!(
        "\n\nWhen you make something the user can look at, such as a web page, a picture, a PDF or a document, show it to them with {show}. It appears as a card they open right in this app on their Mac, iPhone or iPad. That is how the user sees your work, so never ask them to publish it, upload it to a hosting site, set up a tunnel or open files themselves. When they ask to see something that is already in the project folder, show that file."
    );
    if offered(&check) {
        note.push_str(&format!(
            " Check a web page with {check} before you show it, and fix what it reports."
        ));
    }
    note
}

/// `previews` for history: the trace's `preview` events, oldest first.
pub fn history(trace: &[Value]) -> Vec<Value> {
    trace
        .iter()
        .filter(|e| e["type"] == "preview")
        .map(|e| {
            // Cards from before workspaces have no `url`: their file is in the shared folder.
            let url = match (e["url"].as_str(), e["path"].as_str()) {
                (Some(u), _) => json!(u),
                (None, Some(p)) => json!(format!("/v1/files/{}", percent_path(p))),
                (None, None) => Value::Null,
            };
            let mut p = json!({
                "id": e["preview"], "run": e["run"], "seq": e["seq"], "ts": e["ts"],
                "path": e["path"], "title": e["title"], "kind": e["kind"], "url": url,
            });
            for k in ["checked", "loaded", "errors", "image"] {
                if let Some(v) = e.get(k) {
                    p[k] = v.clone();
                }
            }
            p
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn project() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join("demo/js")).unwrap();
        std::fs::write(p.join("demo/index.html"), "<h1>dog</h1>").unwrap();
        std::fs::write(p.join("demo/js/app.js"), "console.log(1)").unwrap();
        std::fs::write(p.join("README.md"), "hi").unwrap();
        std::fs::create_dir_all(p.join(".git")).unwrap();
        std::fs::write(p.join(".git/config"), "x").unwrap();
        std::fs::write(p.join("server.pem"), "x").unwrap();
        d
    }

    fn rel(root: &Path, p: &str) -> Result<String, Refusal> {
        open(root, &split(p)?).map(|o| o.rel)
    }

    #[test]
    fn files_inside_open_and_folders_open_their_index() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        assert_eq!(rel(&root, "demo/index.html").unwrap(), "demo/index.html");
        assert_eq!(rel(&root, "demo").unwrap(), "demo/index.html");
        assert_eq!(rel(&root, "demo/").unwrap(), "demo/index.html");
        assert_eq!(rel(&root, "demo/js/app.js").unwrap(), "demo/js/app.js");
        assert_eq!(rel(&root, "README.md").unwrap(), "README.md");
        assert_eq!(rel(&root, "demo/js"), Err(Refusal::NotFound));
        assert_eq!(rel(&root, "nope.html"), Err(Refusal::NotFound));
    }

    #[test]
    fn nothing_outside_hidden_or_secret_opens() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        for (p, why) in [
            ("../etc/passwd", Refusal::BadPath),
            ("demo/../../x", Refusal::BadPath),
            ("demo/./index.html", Refusal::BadPath),
            ("demo//index.html", Refusal::BadPath),
            (".git/config", Refusal::Hidden),
            ("demo/.env", Refusal::Hidden),
            ("server.pem", Refusal::Secret),
            ("keys/id_ed25519", Refusal::Secret),
            ("a\\b", Refusal::BadPath),
        ] {
            assert_eq!(rel(&root, p), Err(why), "{p}");
        }
    }

    #[test]
    fn links_are_never_followed() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        symlink(outside.path(), root.join("out")).unwrap();
        symlink(outside.path().join("secret.txt"), root.join("demo/s.txt")).unwrap();
        symlink(root.join("README.md"), root.join("inside.md")).unwrap();
        assert_eq!(rel(&root, "out/secret.txt"), Err(Refusal::Link));
        assert_eq!(rel(&root, "demo/s.txt"), Err(Refusal::Link));
        assert_eq!(rel(&root, "inside.md"), Err(Refusal::Link));
    }

    #[test]
    fn a_fifo_is_not_a_file() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        let p = CString::new(root.join("pipe").to_string_lossy().as_bytes()).unwrap();
        // SAFETY: mkfifo with a valid path.
        assert_eq!(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }, 0);
        assert_eq!(rel(&root, "pipe"), Err(Refusal::NotAFile));
    }

    #[test]
    fn agent_paths_become_project_paths() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        let host = format!("{}/demo/index.html", root.display());
        for given in [
            "demo/index.html",
            "./demo/index.html",
            "/work/demo/index.html",
            host.as_str(),
        ] {
            assert_eq!(
                agent_path(&root, given).unwrap(),
                "demo/index.html",
                "{given}"
            );
        }
        assert_eq!(agent_path(&root, "/etc/passwd"), Err(Refusal::BadPath));
        assert_eq!(agent_path(&root, "~/x"), Err(Refusal::BadPath));
        let sibling = format!("{}x/a", root.display());
        assert_eq!(agent_path(&root, &sibling), Err(Refusal::BadPath));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn kinds_and_types() {
        assert_eq!(kind("demo/index.html"), "page");
        assert_eq!(kind("a.PNG"), "image");
        assert_eq!(kind("a.pdf"), "pdf");
        assert_eq!(kind("a.mov"), "video");
        assert_eq!(kind("notes.md"), "text");
        assert_eq!(kind("Makefile"), "file");
        assert_eq!(content_type("x.mjs"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("x.unknown"), "application/octet-stream");
    }

    #[test]
    fn share_links_open_their_folder_until_stopped() {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        let state = tempfile::tempdir().unwrap();
        let pv = Previews::new(state.path().join("previews"));
        let s = pv.share(&root, "demo").unwrap();
        assert_eq!(s.file, "demo/index.html");
        let token = s
            .path
            .strip_prefix("/s/")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        assert!(s.path.ends_with("/index.html"));
        assert_eq!(
            pv.scope_for(token),
            Some(("demo".to_string(), Some(root.display().to_string()))),
            "a new link keeps the folder it was made in"
        );
        let text = std::fs::read_to_string(state.path().join("previews/shares.json")).unwrap();
        assert!(!text.contains(token), "the token is kept only as a hash");
        let mode = std::fs::metadata(state.path().join("previews/shares.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(pv.list_shares().len(), 1);
        assert!(pv.stop_share(&s.id).unwrap());
        assert_eq!(pv.scope_for(token), None);
        assert!(pv.share(&root, ".git/config").is_err());
        assert!(pv.share(&root, "server.pem").is_err());
        assert_eq!(pv.scope_for(&"0".repeat(64)), None);
        assert_eq!(pv.scope_for("short"), None);
    }

    #[tokio::test]
    async fn a_render_waits_for_the_mac_and_none_without_one() {
        let state = tempfile::tempdir().unwrap();
        let pv = Arc::new(Previews::new(state.path().join("previews")));
        let cancel = CancellationToken::new();
        assert!(pv
            .render("pv_AAAA1", "demo/index.html", None, &cancel)
            .await
            .is_none());

        // A Mac starts polling; a render is handed to it and answered.
        let mac = {
            let pv = pv.clone();
            tokio::spawn(async move {
                let job = pv.next_job().await.expect("a job");
                assert_eq!(job.path, "demo/index.html");
                assert_eq!(
                    job.url.as_deref(),
                    Some("/v1/conversations/conv_AAAA1/files/demo/index.html")
                );
                let png = b"\x89PNG\r\n\x1a\nrest";
                pv.save_image(&job.id, png).unwrap();
                assert!(pv.deliver(
                    &job.id,
                    RenderResult {
                        loaded: true,
                        title: Some("Dog".into()),
                        errors: vec!["TypeError: x".into()],
                        ..Default::default()
                    }
                ));
            })
        };
        for _ in 0..200 {
            if pv.renderer_ready() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let r = pv
            .render(
                "pv_BBBB2",
                "demo/index.html",
                Some("/v1/conversations/conv_AAAA1/files/demo/index.html"),
                &cancel,
            )
            .await
            .unwrap();
        mac.await.unwrap();
        assert!(r.loaded && r.image);
        assert_eq!(r.title.as_deref(), Some("Dog"));
        assert!(check_text(&r).contains("TypeError"));
        assert!(pv.image_path("pv_BBBB2").is_file());
        // Nobody waits any more.
        assert!(!pv.deliver("pv_BBBB2", RenderResult::default()));
        assert!(pv.save_image("pv_BBBB2", b"\x89PNG\r\n\x1a\n").is_err());
    }

    #[test]
    fn extract_html_title_parses_decodes_and_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("page.html");
        std::fs::write(
            &p,
            "<!doctype html><html><head><TITLE lang=\"en\">  Bill &amp; Tip\nSplitter </TITLE></head></html>",
        )
        .unwrap();
        let mut f = std::fs::File::open(&p).unwrap();
        assert_eq!(
            extract_html_title(&mut f).as_deref(),
            Some("Bill & Tip Splitter")
        );

        let p2 = dir.path().join("notitle.html");
        std::fs::write(&p2, "<titlebar>ignored</titlebar><h1>Hello</h1>").unwrap();
        let mut f2 = std::fs::File::open(&p2).unwrap();
        assert_eq!(extract_html_title(&mut f2), None);

        let p3 = dir.path().join("secret.html");
        std::fs::write(
            &p3,
            "<title>Key sk-ant-api03-1234567890abcdef1234567890abcdef</title>",
        )
        .unwrap();
        let mut f3 = std::fs::File::open(&p3).unwrap();
        let t = extract_html_title(&mut f3).unwrap();
        assert!(!t.contains("sk-ant-api03-1234567890"), "{t}");
    }

    #[test]
    fn snapshot_and_diff_html_files_skips_symlinks_hidden_and_caps() {
        let dir = project();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        let secret_html = outside.path().join("escape.html");
        std::fs::write(&secret_html, "<title>Secret</title>").unwrap();

        let before = snapshot_html_files(root);
        assert!(before.contains_key("demo/index.html"));

        // New regular HTML files at various depths.
        std::fs::write(
            root.join("bill-splitter.html"),
            "<title>Bill Splitter</title>",
        )
        .unwrap();
        std::fs::write(root.join("index.html"), "<title>Home</title>").unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/deep.html"), "<title>Deep</title>").unwrap();
        // Symlink escape and hidden/ignored directories must never appear.
        symlink(&secret_html, root.join("evil.html")).unwrap();
        symlink(outside.path(), root.join("linked_dir")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join(".hidden/leak.html"), "<title>Hidden</title>").unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/doc.html"), "<title>Dep</title>").unwrap();

        let after = snapshot_html_files(root);
        let diff = diff_html_snapshots(&before, &after);
        assert_eq!(
            diff,
            vec!["index.html", "bill-splitter.html", "a/b/deep.html"]
        );
        assert!(!after.contains_key("evil.html"));
        assert!(!after.contains_key("linked_dir/escape.html"));
        assert!(!after.contains_key(".hidden/leak.html"));
        assert!(!after.contains_key("node_modules/pkg/doc.html"));

        // Cap at MAX_AUTO_PREVIEWS.
        for i in 0..8 {
            std::fs::write(root.join(format!("p{i}.html")), "<title>P</title>").unwrap();
        }
        let after2 = snapshot_html_files(root);
        let diff2 = diff_html_snapshots(&before, &after2);
        assert_eq!(diff2.len(), MAX_AUTO_PREVIEWS);
    }

    #[test]
    fn hidden_entries_never_move_the_scan_cap_or_make_old_pages_new() {
        // A folder exactly at the cap: MAX_SCAN_ENTRIES visible entries, with an old page the
        // breadth-first scan reaches last.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("z")).unwrap();
        for i in 0..MAX_SCAN_ENTRIES - 3 {
            std::fs::write(root.join(format!("a/f{i:05}.txt")), "x").unwrap();
        }
        std::fs::write(root.join("z/old.html"), "<title>Old</title>").unwrap();
        // While the turn starts, a CLI has lots of dot-files and a key lying around
        // (`.claude/`, `.kip/uploads/…`). Counting them used to hit the cap before the old
        // page, so it was missing from `before`…
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        for i in 0..50 {
            std::fs::write(root.join(format!(".hidden{i}")), "x").unwrap();
            std::fs::write(root.join(format!(".claude/s{i}.json")), "x").unwrap();
        }
        std::fs::write(root.join("id_rsa"), "x").unwrap();
        let before = snapshot_html_files(root);
        assert!(!before.truncated);
        assert!(before.contains_key("z/old.html"));

        // …and once they were gone, present in `after`: a card for a page nobody made.
        std::fs::remove_dir_all(root.join(".claude")).unwrap();
        for i in 0..50 {
            std::fs::remove_file(root.join(format!(".hidden{i}"))).unwrap();
        }
        let after = snapshot_html_files(root);
        assert!(!after.truncated);
        assert_eq!(after, before);
        assert!(diff_html_snapshots(&before, &after).is_empty());

        // When a scan does hit the cap, a page it didn't see before is never "new": it may
        // have been there all along.
        let mut partial = before.clone();
        partial.files.remove("z/old.html");
        partial.truncated = true;
        assert!(diff_html_snapshots(&partial, &after).is_empty());
        // A truncated `after` scan still reports a page it reached that a complete `before`
        // didn't have: that page is new.
        let mut cut_after = after.clone();
        cut_after.truncated = true;
        let mut empty_before = HtmlSnapshot::default();
        assert_eq!(
            diff_html_snapshots(&empty_before, &cut_after),
            vec!["z/old.html"]
        );
        // …unless `before` was truncated too.
        empty_before.truncated = true;
        assert!(diff_html_snapshots(&empty_before, &cut_after).is_empty());
        // …but a page whose contents changed since `before` still counts.
        let mut changed = cut_after.clone();
        changed.files.get_mut("z/old.html").unwrap().len += 1;
        assert_eq!(diff_html_snapshots(&before, &changed), vec!["z/old.html"]);
        // And a complete pair of scans reports a new page as before.
        empty_before.truncated = false;
        assert_eq!(
            diff_html_snapshots(&empty_before, &after),
            vec!["z/old.html"]
        );

        // Past the cap the scan says so.
        for i in 0..10 {
            std::fs::write(root.join(format!("a/g{i}.txt")), "x").unwrap();
        }
        assert!(snapshot_html_files(root).truncated);
    }

    #[test]
    fn history_gives_old_cards_a_shared_folder_url() {
        let trace = vec![
            json!({"type": "preview", "preview": "pv_AAAA1", "path": "a b.html", "kind": "page"}),
            json!({"type": "preview", "preview": "pv_BBBB2", "path": "x.html", "kind": "page",
                   "url": "/v1/conversations/conv_AAAA1/files/x.html"}),
        ];
        let h = history(&trace);
        assert_eq!(h[0]["url"], "/v1/files/a%20b.html");
        assert_eq!(h[1]["url"], "/v1/conversations/conv_AAAA1/files/x.html");
        assert_eq!(
            conv_file_url("conv_AAAA1", "demo/index.html"),
            "/v1/conversations/conv_AAAA1/files/demo/index.html"
        );
    }

    #[test]
    fn already_previewed_paths_deduplicates_only_within_same_run() {
        let trace = vec![
            json!({"type": "preview", "run": "run_1", "path": "bill-splitter.html"}),
            json!({"type": "preview", "run": "run_2", "path": "other.html"}),
            json!({"type": "message", "run": "run_1", "path": "ignored.html"}),
        ];
        let seen = already_previewed_paths(&trace, "run_1");
        assert!(seen.contains("bill-splitter.html"));
        assert!(!seen.contains("other.html"));
        assert!(!seen.contains("ignored.html"));
    }
}
