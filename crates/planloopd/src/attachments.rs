//! Photos and files sent with a message (Kip's attach button, drag and drop, paste).
//!
//! An upload (`POST /v1/conversations/{id}/attachments`) is kept with its conversation, at
//! `sessions/<conv>/attachments/<att_id>/` as `data` and `meta.json`, and joins a message only
//! when `POST …/messages` names it. Unsent uploads are removed after a day.
//!
//! When a message is posted, each of its attachments is also copied into the project folder
//! the agent's tools work in (`exeat.tools.project`, else the first of `exeat.projects`), at
//! `.kip/uploads/<name>`: `/work/.kip/uploads/<name>` in the sandbox. `.kip/` gets a
//! `.gitignore` of `*`, so the uploads never show in the project's git status. The sandbox
//! can write in that folder, so the copy is made with `openat` and `O_NOFOLLOW` at every
//! step: a link planted there can never send a write anywhere else. Text files are copied
//! with secrets redacted, as everything a person types is. Private keys and password files
//! are refused outright.
//!
//! The model gets a line naming each attachment and where its copy is. A small text file's
//! text is also put in the message. Pictures go to the model as image input when the alias
//! takes pictures (`config::Resolved::vision`); otherwise the message says that this model
//! can't see them, so the agent can say so in plain words.

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::Paths;

/// The most bytes one file may have.
pub const MAX_FILE_BYTES: usize = 50 * 1024 * 1024;
/// The most bytes one picture may have. Kip sends pictures at most 2048 pixels on the long
/// side, so a real one is far smaller.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// The most bytes one video may have. Kip sends videos at 720p.
pub const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
/// The most attachments on one message.
pub const MAX_PER_MESSAGE: usize = 10;
/// Pictures bigger than this go to no model (Anthropic's limit is 5 MB).
pub const MAX_MODEL_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// The most pictures in one model request: the newest ones. Older ones are named only.
pub const MAX_MODEL_IMAGES: usize = 4;
/// Text files up to this many bytes (together, per message) are also put in the message.
pub const MAX_INLINE_TEXT: usize = 32 * 1024;
/// The upload route's body limit: the biggest limit (videos), plus room.
pub const BODY_LIMIT: usize = MAX_VIDEO_BYTES + 64 * 1024;
/// Where copies go, relative to the project folder.
pub const UPLOAD_DIR: &str = ".kip/uploads";
/// Unsent uploads older than this are removed when the next one arrives.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);
/// The key on a history message that carries its pictures to `for_model`. Never sent.
const IMAGES_KEY: &str = "planloop_images";
/// The file a message too long for a task goes in, beside the staged pictures (their names start
/// with a number, so none is ever called this).
pub const LONG_MESSAGE: &str = "message.txt";
/// Picture types every provider takes as input.
const MODEL_IMAGE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];

/// An attachment's record (`meta.json`), as the API and the trace show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub mime: String,
    pub size: u64,
    /// `image`, `video` or `file`.
    pub kind: String,
    pub created: String,
    /// The copy in the project folder, relative to it, once the message is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Joined a message.
    #[serde(default)]
    pub sent: bool,
}

impl Meta {
    pub fn is_image(&self) -> bool {
        self.kind == "image"
    }

    /// The record that goes in the trace and in `GET …/messages`.
    pub fn public(&self) -> Value {
        let mut v = json!({"id": self.id, "name": self.name, "type": self.mime, "size": self.size, "kind": self.kind});
        if let Some(p) = &self.path {
            v["path"] = json!(p);
        }
        v
    }
}

/// Why an upload was refused: HTTP status, a stable code for the apps, and the words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

fn refused(status: u16, code: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        status,
        code,
        message: message.into(),
    }
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("att_").is_some_and(|b| {
        (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

fn dir(paths: &Paths, conv: &str) -> PathBuf {
    paths.conv_dir(conv).join("attachments")
}

/// The picture type the bytes start with. What the client says is never trusted for this.
pub fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.len() >= 12 && &b[4..8] == b"ftyp" {
        match &b[8..12] {
            b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" => {
                Some("image/heic")
            }
            b"avif" | b"avis" => Some("image/avif"),
            _ => None,
        }
    } else {
        None
    }
}

/// The video type the bytes start with: MP4 and QuickTime (`ftyp` boxes that aren't
/// pictures) and WebM.
pub fn sniff_video(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("video/webm");
    }
    if b.len() < 12 || &b[4..8] != b"ftyp" || sniff_image(b).is_some() {
        return None;
    }
    match &b[8..12] {
        b"qt  " => Some("video/quicktime"),
        b"isom" | b"iso2" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1" | b"M4V "
        | b"M4VP" | b"M4VH" | b"3gp4" | b"3gp5" | b"3gp6" | b"dash" | b"MSNV" => Some("video/mp4"),
        _ => None,
    }
}

/// A file name that is safe to show and to create: the last path part, no control
/// characters, at most 120 characters with its extension kept, never `.` or `..`.
pub fn clean_name(raw: &str, mime: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = last
        .chars()
        .filter(|c| !c.is_control() && *c != ':')
        .collect::<String>()
        .trim()
        .trim_end_matches('.')
        .to_string();
    if name.is_empty() || name == "." || name == ".." {
        name = match extension_for(mime) {
            Some(ext) if mime.starts_with("image/") => format!("Photo.{ext}"),
            Some(ext) if mime.starts_with("video/") => format!("Video.{ext}"),
            Some(ext) => format!("File.{ext}"),
            None => "File".into(),
        };
    }
    if name.chars().count() > 120 {
        let (stem, ext) = split_ext(&name);
        let keep = 120 - ext.chars().count();
        name = stem.chars().take(keep).collect::<String>() + &ext;
    }
    name
}

/// ("photo", ".jpg"); a name that only starts with a dot has no extension.
fn split_ext(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 10 => (name[..i].to_string(), name[i..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

fn extension_for(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/avif" => "avif",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "application/json" => "json",
        _ => return None,
    })
}

/// A type from the client: `type/subtype`, plain characters, else by the name's extension.
fn file_type(given: Option<&str>, name: &str) -> String {
    let given = given
        .map(|g| {
            g.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|g| {
            g.len() <= 100
                && g.split_once('/').is_some_and(|(a, b)| {
                    !a.is_empty()
                        && !b.is_empty()
                        && g.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "/.+-_".contains(c))
                })
        });
    if let Some(g) = given.filter(|g| g != "application/octet-stream") {
        return g;
    }
    let ext = split_ext(name).1.to_ascii_lowercase();
    match ext.as_str() {
        ".pdf" => "application/pdf",
        ".txt" | ".log" => "text/plain",
        ".md" | ".markdown" => "text/markdown",
        ".csv" => "text/csv",
        ".json" => "application/json",
        ".html" | ".htm" => "text/html",
        ".xml" => "application/xml",
        ".yaml" | ".yml" => "application/yaml",
        ".zip" => "application/zip",
        ".svg" => "image/svg+xml",
        ".mp3" => "audio/mpeg",
        ".m4a" => "audio/mp4",
        ".wav" => "audio/wav",
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
    .into()
}

/// A file's type by its name's extension alone (`application/octet-stream` when unknown).
pub(crate) fn type_by_name(name: &str) -> String {
    file_type(None, name)
}

/// Text a person could read: a text type or a source-code extension, valid UTF-8, no NULs.
fn as_text<'a>(mime: &str, name: &str, data: &'a [u8]) -> Option<&'a str> {
    let ext = split_ext(name).1.to_ascii_lowercase();
    let texty = mime.starts_with("text/")
        || matches!(
            mime,
            "application/json" | "application/xml" | "application/yaml" | "application/x-yaml"
        )
        || matches!(
            ext.as_str(),
            ".txt"
                | ".md"
                | ".csv"
                | ".tsv"
                | ".json"
                | ".yaml"
                | ".yml"
                | ".toml"
                | ".xml"
                | ".html"
                | ".css"
                | ".js"
                | ".ts"
                | ".tsx"
                | ".jsx"
                | ".py"
                | ".rs"
                | ".go"
                | ".swift"
                | ".kt"
                | ".java"
                | ".c"
                | ".h"
                | ".cpp"
                | ".m"
                | ".rb"
                | ".sh"
                | ".sql"
                | ".log"
                | ".ini"
                | ".conf"
                | ".env"
        );
    if !texty || data.contains(&0) {
        return None;
    }
    std::str::from_utf8(data).ok()
}

/// Private keys and password stores never go to the agent.
fn is_secret_file(name: &str, data: &[u8]) -> bool {
    let n = name.to_ascii_lowercase();
    const NAMES: &[&str] = &[
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        ".netrc",
        ".pgpass",
        ".git-credentials",
        "credentials",
        "login.keychain",
        "login.keychain-db",
    ];
    const EXTS: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".ppk",
        ".kdbx",
        ".keychain",
        ".keychain-db",
        ".mobileprovision",
        ".p8",
    ];
    if NAMES.contains(&n.as_str()) || EXTS.iter().any(|e| n.ends_with(e)) {
        return true;
    }
    let head = &data[..data.len().min(4096)];
    let head = String::from_utf8_lossy(head);
    head.contains("-----BEGIN") && head.contains("PRIVATE KEY")
}

/// Keeps an upload with its conversation. `name` is what the person's file was called;
/// `given_type` the Content-Type the app sent.
pub fn store(
    paths: &Paths,
    conv: &str,
    name: &str,
    given_type: Option<&str>,
    data: &[u8],
) -> Result<Meta, Refused> {
    keep(paths, conv, name, given_type, data, None)
}

/// Checks a file against the limits and keeps it. `sent_from` is set for a file the agent
/// sent from the project folder: it is sent already, and that is its path.
fn keep(
    paths: &Paths,
    conv: &str,
    name: &str,
    given_type: Option<&str>,
    data: &[u8],
    sent_from: Option<String>,
) -> Result<Meta, Refused> {
    if data.is_empty() {
        return Err(refused(400, "empty", "the file is empty"));
    }
    let image = sniff_image(data);
    let video = if image.is_none() {
        sniff_video(data)
    } else {
        None
    };
    if video.is_some() && data.len() > MAX_VIDEO_BYTES {
        return Err(refused(
            413,
            "too_large",
            format!("videos can be up to {} MB", MAX_VIDEO_BYTES / (1024 * 1024)),
        ));
    }
    if video.is_none() && data.len() > MAX_FILE_BYTES {
        return Err(refused(
            413,
            "too_large",
            format!("files can be up to {} MB", MAX_FILE_BYTES / (1024 * 1024)),
        ));
    }
    if image.is_some() && data.len() > MAX_IMAGE_BYTES {
        return Err(refused(
            413,
            "too_large",
            format!("photos can be up to {} MB", MAX_IMAGE_BYTES / (1024 * 1024)),
        ));
    }
    let mime = match image.or(video) {
        Some(t) => t.to_string(),
        None => file_type(given_type, name),
    };
    let name = clean_name(name, &mime);
    if is_secret_file(&name, data) {
        return Err(refused(
            415,
            "secret_file",
            "private keys and password files can't be sent",
        ));
    }
    remove_stale(paths, conv);
    let kind = if image.is_some() {
        "image"
    } else if video.is_some() {
        "video"
    } else {
        "file"
    };
    let meta = Meta {
        id: crate::util::new_id("att_"),
        name,
        mime,
        size: data.len() as u64,
        kind: kind.into(),
        created: crate::util::now_ts(),
        sent: sent_from.is_some(),
        path: sent_from,
    };
    let at = dir(paths, conv).join(&meta.id);
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&at)?;
        std::fs::write(at.join("data"), data)?;
        write_meta(&at, &meta)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_dir_all(&at);
        return Err(refused(
            500,
            "store_failed",
            format!("could not keep the file: {e}"),
        ));
    }
    Ok(meta)
}

/// A file the agent sends the person from the project folder (`user.send_file`): `raw` is
/// relative to the project folder, as the agent's tools show paths (`/work/…` also works).
/// It is read without following links, so nothing outside the folder can be sent, and it
/// goes through the same limits and refusals as an upload. Returns the words for the
/// agent when it can't be sent.
pub fn from_project(paths: &Paths, conv: &str, project: &Path, raw: &str) -> Result<Meta, String> {
    let rel = project_path(raw)?;
    let bytes = read_in(project, &rel).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("there is no file {rel} in the project folder"),
        std::io::ErrorKind::FileTooLarge => format!(
            "{rel} is too big to send (files up to {} MB, videos up to {} MB)",
            MAX_FILE_BYTES / (1024 * 1024),
            MAX_VIDEO_BYTES / (1024 * 1024)
        ),
        _ if e.raw_os_error() == Some(libc::ELOOP) => {
            format!("{rel} is a link; send the file itself")
        }
        _ => format!("could not read {rel}: {e}"),
    })?;
    let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
    keep(paths, conv, &name, None, &bytes, Some(rel.clone())).map_err(|r| match r.code {
        "secret_file" => {
            format!("{rel} looks like a private key or password file; it was not sent")
        }
        _ => format!("{rel} was not sent: {}", r.message),
    })
}

/// `raw` as a path inside the project folder: `/work/` and `./` dropped, no `..`, no
/// other absolute path.
fn project_path(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let rest = raw
        .strip_prefix("/work/")
        .or_else(|| raw.strip_prefix("./"))
        .unwrap_or(raw);
    if rest.starts_with('/') || rest.starts_with('~') {
        return Err(format!(
            "{raw} is outside the project folder; give a path relative to it"
        ));
    }
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        return Err("give the path of a file in the project folder".into());
    }
    if parts.iter().any(|p| *p == ".." || p.contains('\0')) {
        return Err(format!("{raw} climbs out of the project folder"));
    }
    Ok(parts.join("/"))
}

/// Reads `rel` under `project`, opening each folder and the file itself without following
/// a link, so a link the sandbox planted can't reach outside. Only a plain file, and at
/// most the video limit.
fn read_in(project: &Path, rel: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let root = std::fs::File::open(project)?;
    if !root.metadata()?.is_dir() {
        return Err(std::io::Error::other("the project is not a folder"));
    }
    let mut at = OwnedFd::from(root);
    let parts: Vec<&str> = rel.split('/').collect();
    let (last, folders) = parts
        .split_last()
        .expect("project_path gives at least one part");
    for folder in folders {
        let c = cstr(folder)?;
        // SAFETY: openat on a valid directory fd with a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                at.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(last_error());
        }
        // SAFETY: fd was just opened and is owned here.
        at = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    let c = cstr(last)?;
    // SAFETY: as above. O_NONBLOCK so a FIFO can't hang the read; checked below.
    let fd = unsafe {
        libc::openat(
            at.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: as above.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a plain file"));
    }
    if meta.len() > MAX_VIDEO_BYTES as u64 {
        return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_VIDEO_BYTES as u64 + 1)
        .read_to_end(&mut out)?;
    if out.len() > MAX_VIDEO_BYTES {
        return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
    }
    Ok(out)
}

fn write_meta(at: &Path, meta: &Meta) -> std::io::Result<()> {
    let tmp = at.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(meta).unwrap_or_default())?;
    std::fs::rename(tmp, at.join("meta.json"))
}

pub fn load(paths: &Paths, conv: &str, id: &str) -> Option<Meta> {
    if !valid_id(id) {
        return None;
    }
    let text = std::fs::read(dir(paths, conv).join(id).join("meta.json")).ok()?;
    serde_json::from_slice(&text).ok()
}

/// The bytes the person sent.
pub fn data(paths: &Paths, conv: &str, id: &str) -> Option<(Meta, Vec<u8>)> {
    let meta = load(paths, conv, id)?;
    let bytes = std::fs::read(dir(paths, conv).join(id).join("data")).ok()?;
    Some((meta, bytes))
}

fn remove_stale(paths: &Paths, conv: &str) {
    let Ok(entries) = std::fs::read_dir(dir(paths, conv)) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(STALE)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !valid_id(&name) {
            continue;
        }
        match load(paths, conv, &name) {
            Some(m) if m.sent => continue,
            _ => {}
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Claim attachments synchronously without copying bytes: checks each id is an unsent
/// upload of this conversation, marks them `sent = true`, and reserves unique paths under
/// `<project>/.kip/uploads/` (creating 0-byte `O_EXCL` placeholders) when `project` is `Some`.
pub fn claim(
    paths: &Paths,
    conv: &str,
    ids: &[String],
    project: Option<&Path>,
) -> Result<Vec<Meta>, (u16, String)> {
    if ids.len() > MAX_PER_MESSAGE {
        return Err((
            400,
            format!("a message can carry up to {MAX_PER_MESSAGE} attachments"),
        ));
    }
    let mut out: Vec<Meta> = Vec::new();
    for id in ids {
        if out.iter().any(|m| &m.id == id) {
            continue;
        }
        match load(paths, conv, id) {
            Some(m) if !m.sent => out.push(m),
            Some(_) => return Err((409, format!("attachment {id} was already sent"))),
            None => return Err((404, format!("unknown attachment {id}"))),
        }
    }
    for m in &mut out {
        if let Some(proj) = project {
            match reserve_place(proj, &m.name) {
                Ok(name) => m.path = Some(format!("{UPLOAD_DIR}/{name}")),
                Err(e) => eprintln!(
                    "planloopd: could not reserve {} in {}: {e}",
                    m.id,
                    proj.display()
                ),
            }
        }
        m.sent = true;
        let _ = write_meta(&dir(paths, conv).join(&m.id), m);
    }
    Ok(out)
}

/// Undoes `claim` for a message whose run was refused before the agent saw it, so sending the
/// same message again can carry them.
pub fn unclaim(paths: &Paths, conv: &str, ids: &[String], project: Option<&Path>) {
    for id in ids {
        if let Some(mut m) = load(paths, conv, id).filter(|m| m.sent) {
            release_reserved_copies(std::slice::from_ref(&m), project);
            m.sent = false;
            m.path = None;
            let _ = write_meta(&dir(paths, conv).join(&m.id), &m);
        }
    }
}

/// Copies claimed attachments' bytes into their reserved paths under `<project>/.kip/uploads/`,
/// redacting secrets from text files. Intended to run off the HTTP request thread via
/// `spawn_blocking`.
pub fn copy_to_project(
    paths: &Paths,
    conv: &str,
    metas: Vec<Meta>,
    project: Option<&Path>,
) -> Vec<Meta> {
    let mut out = Vec::with_capacity(metas.len());
    for mut m in metas {
        if let (Some(project), Some((_, bytes))) = (project, data(paths, conv, &m.id)) {
            let bytes = match as_text(&m.mime, &m.name, &bytes) {
                Some(text) => planloop_contract::redact_secrets(text).into_bytes(),
                None => bytes,
            };
            let res = match m
                .path
                .as_deref()
                .and_then(|p| p.strip_prefix(&format!("{UPLOAD_DIR}/")))
            {
                Some(reserved_name) => write_reserved_place(project, reserved_name, &bytes)
                    .map(|()| reserved_name.to_string()),
                None => place(project, &m.name, &bytes),
            };
            match res {
                Ok(name) => {
                    let rel = format!("{UPLOAD_DIR}/{name}");
                    if m.path.as_deref() != Some(rel.as_str()) {
                        m.path = Some(rel);
                        let _ = write_meta(&dir(paths, conv).join(&m.id), &m);
                    }
                }
                Err(e) => eprintln!(
                    "planloopd: could not copy {} into {}: {e}",
                    m.id,
                    project.display()
                ),
            }
        }
        out.push(m);
    }
    out
}

/// Removes reserved `.kip/uploads/` placeholders for a queued message cancelled before running.
pub fn release_reserved_copies(metas: &[Meta], project: Option<&Path>) {
    let Some(project) = project else {
        return;
    };
    for m in metas {
        let Some(name) = m
            .path
            .as_deref()
            .and_then(|p| p.strip_prefix(&format!("{UPLOAD_DIR}/")))
        else {
            continue;
        };
        if let Ok(root) = std::fs::File::open(project) {
            if let Ok(kip) = open_subdir(&OwnedFd::from(root), ".kip") {
                if let Ok(uploads) = open_subdir(&kip, "uploads") {
                    if let Ok(c) = cstr(name) {
                        use std::os::fd::AsRawFd;
                        // SAFETY: unlinkat on a verified O_DIRECTORY|O_NOFOLLOW fd.
                        unsafe {
                            libc::unlinkat(uploads.as_raw_fd(), c.as_ptr(), 0);
                        }
                    }
                }
            }
        }
    }
}

/// The attachments a message names: each must be an unsent upload of this conversation.
pub fn take(paths: &Paths, conv: &str, ids: &[String]) -> Result<Vec<Meta>, (u16, String)> {
    if ids.len() > MAX_PER_MESSAGE {
        return Err((
            400,
            format!("a message can carry up to {MAX_PER_MESSAGE} attachments"),
        ));
    }
    let mut out: Vec<Meta> = Vec::new();
    for id in ids {
        if out.iter().any(|m| &m.id == id) {
            continue;
        }
        match load(paths, conv, id) {
            Some(m) if !m.sent => out.push(m),
            Some(_) => return Err((409, format!("attachment {id} was already sent"))),
            None => return Err((404, format!("unknown attachment {id}"))),
        }
    }
    Ok(out)
}

/// Copies the message's attachments into the project folder (when there is one) and marks
/// them sent. Returns them as the trace records them.
pub fn send(paths: &Paths, conv: &str, metas: Vec<Meta>, project: Option<&Path>) -> Vec<Meta> {
    let mut out = Vec::with_capacity(metas.len());
    for mut m in metas {
        if let (Some(project), Some((_, bytes))) = (project, data(paths, conv, &m.id)) {
            let bytes = match as_text(&m.mime, &m.name, &bytes) {
                Some(text) => planloop_contract::redact_secrets(text).into_bytes(),
                None => bytes,
            };
            match place(project, &m.name, &bytes) {
                Ok(name) => m.path = Some(format!("{UPLOAD_DIR}/{name}")),
                Err(e) => eprintln!(
                    "planloopd: could not copy {} into {}: {e}",
                    m.id,
                    project.display()
                ),
            }
        }
        m.sent = true;
        let _ = write_meta(&dir(paths, conv).join(&m.id), &m);
        out.push(m);
    }
    out
}

fn cstr(s: &str) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(s).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// `name` as a folder inside `parent`, made if missing, never through a link.
fn open_subdir(parent: &OwnedFd, name: &str) -> std::io::Result<OwnedFd> {
    use std::os::fd::AsRawFd;
    let c = cstr(name)?;
    // SAFETY: plain syscalls on a valid directory fd and a NUL-terminated name.
    unsafe {
        if libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o755) != 0 {
            let e = last_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        let fd = libc::openat(
            parent.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(last_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// A new file `name` in `dir`, never replacing or following anything.
fn create_new(dir: &OwnedFd, name: &str) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let c = cstr(name)?;
    // SAFETY: as above.
    unsafe {
        let fd = libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        );
        if fd < 0 {
            return Err(last_error());
        }
        Ok(std::fs::File::from_raw_fd(fd))
    }
}

/// Reserves `<project>/.kip/uploads/<name>` (or `name 2`, `name 3`… when taken) as a
/// 0-byte file without reading or copying attachment bytes, returning the reserved filename.
pub fn reserve_place(project: &Path, name: &str) -> std::io::Result<String> {
    let root = std::fs::File::open(project)?;
    if !root.metadata()?.is_dir() {
        return Err(std::io::Error::other("the project is not a folder"));
    }
    let root = OwnedFd::from(root);
    let kip = open_subdir(&root, ".kip")?;
    if let Ok(mut f) = create_new(&kip, ".gitignore") {
        let _ = f.write_all(b"# Photos and files sent from Kip. Not part of the project.\n*\n");
    }
    let uploads = open_subdir(&kip, "uploads")?;
    let (stem, ext) = split_ext(name);
    for n in 1..=200 {
        let candidate = if n == 1 {
            name.to_string()
        } else {
            format!("{stem} {n}{ext}")
        };
        match create_new(&uploads, &candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many files with that name"))
}

/// Writes `bytes` into an already-reserved `<project>/.kip/uploads/<name>` safely with
/// `O_NOFOLLOW`, falling back to `place` if the placeholder was removed meanwhile.
fn write_reserved_place(project: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let root = std::fs::File::open(project)?;
    if !root.metadata()?.is_dir() {
        return Err(std::io::Error::other("the project is not a folder"));
    }
    let root = OwnedFd::from(root);
    let kip = open_subdir(&root, ".kip")?;
    let uploads = open_subdir(&kip, "uploads")?;
    let c = cstr(name)?;
    // SAFETY: openat on verified O_DIRECTORY|O_NOFOLLOW fd with O_NOFOLLOW.
    let fd = unsafe {
        libc::openat(
            uploads.as_raw_fd(),
            c.as_ptr(),
            libc::O_WRONLY | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        // SAFETY: fd is a freshly opened regular file descriptor owned by this function.
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        return f.write_all(bytes);
    }
    let err = last_error();
    if err.kind() == std::io::ErrorKind::NotFound {
        let mut f = create_new(&uploads, name)?;
        return f.write_all(bytes);
    }
    Err(err)
}

/// Writes `bytes` as `<project>/.kip/uploads/<name>`, or `name 2`, `name 3`… when taken.
/// Returns the name used.
pub fn place(project: &Path, name: &str, bytes: &[u8]) -> std::io::Result<String> {
    let candidate = reserve_place(project, name)?;
    write_reserved_place(project, &candidate, bytes)?;
    Ok(candidate)
}

fn size_words(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f < KB {
        format!("{n} bytes")
    } else if f < KB * KB {
        format!("{:.0} KB", f / KB)
    } else {
        format!("{:.1} MB", f / (KB * KB))
    }
}

/// The user message the model gets for a message with attachments: the person's text, a
/// line per attachment, and the text of small text files. `atts` are trace records
/// (`Meta::public`). The pictures ride along under a key that `for_model` turns into image
/// input or a note, and that is never sent as it is.
/// Per-turn staged image copies for unmodified host CLI agents (e.g. `agy --add-dir=…`).
/// Dropping this value removes the temporary staging directory and all staged copies.
pub struct StagedAgyImages {
    _dir: Option<tempfile::TempDir>,
    pub files: Vec<(String, PathBuf)>,
    pub extra_dirs: Vec<PathBuf>,
    /// Whether `LONG_MESSAGE` is there too.
    message: bool,
}

impl StagedAgyImages {
    /// An empty staging result (no attachments for this turn).
    pub fn none() -> Self {
        Self {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        }
    }

    /// The per-turn staging directory, when any attachment was staged.
    pub fn dir(&self) -> Option<&Path> {
        if self.files.is_empty() && !self.message {
            None
        } else {
            self._dir.as_ref().map(|d| d.path())
        }
    }

    /// Put a message too long for the task in `LONG_MESSAGE`, readable in the container.
    pub fn add_message(&mut self, text: &str) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = match self._dir.take() {
            Some(d) => d,
            None => tempfile::Builder::new()
                .prefix("planloop-message-")
                .tempdir()?,
        };
        let path = dir.path().join(LONG_MESSAGE);
        self._dir = Some(dir);
        std::fs::write(&path, text)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        self.message = true;
        Ok(())
    }
}

fn valid_conv_id(conv: &str) -> bool {
    conv.strip_prefix("conv_").is_some_and(|b| {
        (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// Read `sessions/<conv>/attachments/<id>/data` using `O_NOFOLLOW` at every step below the
/// attachments directory, rejecting symlinks, non-regular files, and files larger than `max_bytes`.
fn read_attachment_image_nofollow(
    conv_att_dir: &Path,
    id: &str,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let base_c = cstr(conv_att_dir.to_str()?).ok()?;
    // SAFETY: open directory path with NUL-terminated string.
    let base_fd = unsafe {
        let fd = libc::open(
            base_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd)
    };
    let id_c = cstr(id).ok()?;
    // SAFETY: openat on valid directory fd with validated att_ id.
    let item_fd = unsafe {
        let fd = libc::openat(
            base_fd.as_raw_fd(),
            id_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd)
    };
    let data_c = cstr("data").ok()?;
    // SAFETY: openat on valid item dir fd with O_NOFOLLOW | O_NONBLOCK so symlinks/FIFOs fail.
    let file = unsafe {
        let fd = libc::openat(
            item_fd.as_raw_fd(),
            data_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        );
        if fd < 0 {
            return None;
        }
        std::fs::File::from_raw_fd(fd)
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    let sniffed = sniff_image(&bytes)?;
    if !MODEL_IMAGE_TYPES.contains(&sniffed) {
        return None;
    }
    Some(bytes)
}

/// Stage only the newest `MAX_MODEL_IMAGES` supported image attachments (each <= `MAX_MODEL_IMAGE_BYTES`)
/// referenced in `history` into a fresh per-turn `tempfile::TempDir`.
///
/// - Validates `conv` and `att_` IDs.
/// - Reads source files with `O_NOFOLLOW` (never follows symlinks).
/// - Writes fresh copies with `O_CREAT | O_EXCL | O_NOFOLLOW` into the per-turn temp dir.
/// - Exposes ONLY that per-turn temp dir via `extra_dirs` (never `sessions/<conv>/attachments`).
/// - Cleans up automatically when `StagedAgyImages` is dropped.
pub fn stage_agy_images(paths: &Paths, history: &[Value]) -> StagedAgyImages {
    let mut selected: Vec<(String, String, String, String)> = Vec::new();
    let mut budget = MAX_MODEL_IMAGES;
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();

    for m in history.iter().rev() {
        if budget == 0 {
            break;
        }
        let Some(conv) = m[IMAGES_KEY]["conv"].as_str().filter(|c| valid_conv_id(c)) else {
            continue;
        };
        let Some(imgs) = m[IMAGES_KEY]["images"].as_array() else {
            continue;
        };
        for img in imgs.iter().rev() {
            if budget == 0 {
                break;
            }
            let Some(id) = img["id"].as_str().filter(|id| valid_id(id)) else {
                continue;
            };
            let size = img["size"].as_u64().unwrap_or(u64::MAX);
            let mime = img["type"].as_str().unwrap_or("");
            if size > MAX_MODEL_IMAGE_BYTES || !MODEL_IMAGE_TYPES.contains(&mime) {
                continue;
            }
            if !seen.insert((conv.to_string(), id.to_string())) {
                continue;
            }
            let raw_name = img["name"].as_str().unwrap_or("image");
            let safe_name = clean_name(raw_name, mime);
            selected.push((
                conv.to_string(),
                id.to_string(),
                safe_name,
                mime.to_string(),
            ));
            budget -= 1;
        }
    }
    selected.reverse();

    if selected.is_empty() {
        return StagedAgyImages {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        };
    }

    let Ok(tempdir) = tempfile::Builder::new()
        .prefix("planloop-agy-img-")
        .tempdir()
    else {
        return StagedAgyImages {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        };
    };

    let stage_root = tempdir.path().to_path_buf();
    let Some(stage_root_str) = stage_root.to_str() else {
        return StagedAgyImages {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        };
    };
    let Ok(stage_c) = cstr(stage_root_str) else {
        return StagedAgyImages {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        };
    };
    // SAFETY: open our freshly created tempdir with O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
    let stage_fd = unsafe {
        let fd = libc::open(
            stage_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return StagedAgyImages {
                _dir: None,
                files: Vec::new(),
                extra_dirs: Vec::new(),
                message: false,
            };
        }
        OwnedFd::from_raw_fd(fd)
    };

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for (idx, (conv, id, safe_name, _mime)) in selected.into_iter().enumerate() {
        let conv_att_dir = dir(paths, &conv);
        let Some(bytes) = read_attachment_image_nofollow(&conv_att_dir, &id, MAX_MODEL_IMAGE_BYTES)
        else {
            continue;
        };
        let unique_name = format!("{}_{}", idx + 1, safe_name);
        let Ok(mut out) = create_new(&stage_fd, &unique_name) else {
            continue;
        };
        if out.write_all(&bytes).is_ok() {
            files.push((safe_name, stage_root.join(&unique_name)));
        }
    }

    if files.is_empty() {
        StagedAgyImages {
            _dir: None,
            files: Vec::new(),
            extra_dirs: Vec::new(),
            message: false,
        }
    } else {
        StagedAgyImages {
            _dir: Some(tempdir),
            files,
            extra_dirs: vec![stage_root],
            message: false,
        }
    }
}

pub fn model_message(paths: &Paths, conv: &str, content: &str, atts: &[Value]) -> Value {
    let mut text = content.to_string();
    let mut lines: Vec<String> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    let mut inline = String::new();
    for a in atts {
        let name = a["name"].as_str().unwrap_or("file");
        let size = a["size"].as_u64().unwrap_or(0);
        let image = a["kind"] == "image";
        let what = match a["kind"].as_str() {
            Some("image") => "picture",
            Some("video") => "video",
            _ => "file",
        };
        let place = match a["path"].as_str() {
            Some(p) => format!("saved in the project folder as {p}"),
            None => "not saved in a project folder, so tools can't open it".into(),
        };
        lines.push(format!("- {name} ({what}, {}), {place}", size_words(size)));
        if image {
            images.push(json!({"id": a["id"], "type": a["type"], "size": size, "name": name}));
        } else if let Some(id) = a["id"].as_str() {
            if let Some((m, bytes)) = data(paths, conv, id) {
                if let Some(t) = as_text(&m.mime, &m.name, &bytes) {
                    if inline.len() + t.len() <= MAX_INLINE_TEXT {
                        let t = planloop_contract::redact_secrets(t);
                        inline.push_str(&format!("\n\nThe text of {name}:\n```\n{t}\n```"));
                    }
                }
            }
        }
    }
    if !lines.is_empty() {
        if !text.trim().is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("[The person attached:\n");
        text.push_str(&lines.join("\n"));
        text.push(']');
        text.push_str(&inline);
    }
    let mut m = json!({"role": "user", "content": text});
    if !images.is_empty() {
        m[IMAGES_KEY] = json!({"conv": conv, "images": images});
    }
    m
}

/// What the model is sent: `messages` with the pictures turned into image input when the
/// model takes pictures (the newest `MAX_MODEL_IMAGES`), else into a note. Returns the
/// messages and whether any picture went in.
pub fn for_model(paths: &Paths, messages: &[Value], vision: bool) -> (Vec<Value>, bool) {
    // Which pictures go in: the newest ones, counted from the end.
    let mut budget = if vision { MAX_MODEL_IMAGES } else { 0 };
    let mut keep: Vec<Vec<bool>> = vec![Vec::new(); messages.len()];
    for (i, m) in messages.iter().enumerate().rev() {
        let Some(imgs) = m[IMAGES_KEY]["images"].as_array() else {
            continue;
        };
        for img in imgs.iter().rev() {
            let ok = budget > 0
                && img["size"].as_u64().unwrap_or(u64::MAX) <= MAX_MODEL_IMAGE_BYTES
                && img["type"]
                    .as_str()
                    .is_some_and(|t| MODEL_IMAGE_TYPES.contains(&t));
            if ok {
                budget -= 1;
            }
            keep[i].push(ok);
        }
        keep[i].reverse();
    }
    let mut any = false;
    let out = messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let Some(info) = m.get(IMAGES_KEY) else {
                return m.clone();
            };
            let mut m = m.clone();
            m.as_object_mut().unwrap().remove(IMAGES_KEY);
            let conv = info["conv"].as_str().unwrap_or("");
            let imgs = info["images"].as_array().cloned().unwrap_or_default();
            let mut parts: Vec<Value> = Vec::new();
            let mut left_out: Vec<&str> = Vec::new();
            for (img, ok) in imgs.iter().zip(keep[i].iter()) {
                let name = img["name"].as_str().unwrap_or("picture");
                let loaded = ok
                    .then(|| data(paths, conv, img["id"].as_str().unwrap_or("")))
                    .flatten();
                match loaded {
                    Some((meta, bytes)) => parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{};base64,{}", meta.mime, base64(&bytes))},
                    })),
                    None => left_out.push(name),
                }
            }
            let mut text = m["content"].as_str().unwrap_or("").to_string();
            if !left_out.is_empty() {
                let names = left_out.join(", ");
                text.push_str(&if vision {
                    format!("\n\n[Not shown to you here: {names}. It was shown earlier, or it is too big or in a format you can't take.]")
                } else {
                    format!("\n\n[You can't see pictures with the model in use, so {names} wasn't shown to you. If the person asks about it, say plainly that you can't see pictures right now. You can still work with the file itself.]")
                });
            }
            if parts.is_empty() {
                m["content"] = json!(text);
            } else {
                any = true;
                parts.insert(0, json!({"type": "text", "text": text}));
                m["content"] = json!(parts);
            }
            m
        })
        .collect();
    (out, any)
}

/// The text of a message whose content may be a list of parts.
pub fn text_len(m: &Value) -> usize {
    match &m["content"] {
        Value::String(s) => s.len(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| p["text"].as_str().map_or(1000 * 4, str::len))
            .sum(),
        _ => 0,
    }
}

/// Standard base64 with padding.
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0];

    fn conv(paths: &Paths) -> String {
        let id = "conv_01TESTTESTTESTTEST".to_string();
        std::fs::create_dir_all(paths.conv_dir(&id)).unwrap();
        id
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xFF, 0xFE, 0xFD]), "//79");
    }

    #[test]
    fn pictures_are_known_by_their_bytes_not_their_name() {
        assert_eq!(sniff_image(JPEG), Some("image/jpeg"));
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"\0\0\0\x18ftypheic\0\0"), Some("image/heic"));
        assert_eq!(sniff_image(b"hello"), None);
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let c = conv(&paths);
        let m = store(&paths, &c, "notes.txt", Some("text/plain"), JPEG).unwrap();
        assert_eq!((m.kind.as_str(), m.mime.as_str()), ("image", "image/jpeg"));
        let m = store(&paths, &c, "x.jpg", Some("image/jpeg"), b"just text").unwrap();
        assert_eq!(m.kind, "file");
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("../../etc/passwd", "text/plain"), "passwd");
        assert_eq!(clean_name("C:\\Users\\me\\a.png", "image/png"), "a.png");
        assert_eq!(clean_name("..", "image/jpeg"), "Photo.jpg");
        assert_eq!(clean_name("", "application/pdf"), "File.pdf");
        assert_eq!(clean_name("a\nb\u{0}.txt", "text/plain"), "ab.txt");
        let long = format!("{}.pdf", "x".repeat(300));
        let c = clean_name(&long, "application/pdf");
        assert_eq!(c.chars().count(), 120);
        assert!(c.ends_with(".pdf"));
    }

    #[test]
    fn keys_and_oversized_files_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let c = conv(&paths);
        let e = store(&paths, &c, "id_ed25519", None, b"x").unwrap_err();
        assert_eq!((e.status, e.code), (415, "secret_file"));
        let e = store(&paths, &c, "server.pem", None, b"x").unwrap_err();
        assert_eq!(e.code, "secret_file");
        let key = b"-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n";
        assert_eq!(
            store(&paths, &c, "notes.txt", None, key).unwrap_err().code,
            "secret_file"
        );
        let e = store(&paths, &c, "a.txt", None, b"").unwrap_err();
        assert_eq!(e.code, "empty");
        let big = vec![b'a'; MAX_FILE_BYTES + 1];
        assert_eq!(
            store(&paths, &c, "a.txt", None, &big).unwrap_err().status,
            413
        );
    }

    #[test]
    fn sending_copies_into_the_project_once_and_redacts_text() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path().join("home"));
        let project = d.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let c = conv(&paths);
        let secret = "token = sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nhello\n";
        let a = store(
            &paths,
            &c,
            "notes.txt",
            Some("text/plain"),
            secret.as_bytes(),
        )
        .unwrap();
        let b = store(&paths, &c, "notes.txt", Some("text/plain"), b"second").unwrap();
        let p = store(&paths, &c, "IMG_1.jpg", Some("image/jpeg"), JPEG).unwrap();
        let ids = vec![a.id.clone(), b.id.clone(), p.id.clone()];
        let metas = take(&paths, &c, &ids).unwrap();
        let sent = send(&paths, &c, metas, Some(&project));
        assert_eq!(sent[0].path.as_deref(), Some(".kip/uploads/notes.txt"));
        assert_eq!(sent[1].path.as_deref(), Some(".kip/uploads/notes 2.txt"));
        assert_eq!(sent[2].path.as_deref(), Some(".kip/uploads/IMG_1.jpg"));
        let copied = std::fs::read_to_string(project.join(".kip/uploads/notes.txt")).unwrap();
        assert!(!copied.contains("sk-ant-api03"), "{copied}");
        assert!(copied.contains("hello"));
        assert_eq!(
            std::fs::read(project.join(".kip/uploads/IMG_1.jpg")).unwrap(),
            JPEG
        );
        assert!(std::fs::read_to_string(project.join(".kip/.gitignore"))
            .unwrap()
            .contains("\n*\n"));
        // The original stays as it was, for the person's own devices.
        assert_eq!(data(&paths, &c, &a.id).unwrap().1, secret.as_bytes());
        // Sent once.
        assert_eq!(take(&paths, &c, &ids).unwrap_err().0, 409);
        assert_eq!(
            take(&paths, &c, &["att_NOPE1234".into()]).unwrap_err().0,
            404
        );
    }

    #[test]
    fn a_link_planted_in_the_project_is_never_followed() {
        let d = tempfile::tempdir().unwrap();
        let project = d.path().join("project");
        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir_all(project.join(".kip")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, project.join(".kip/uploads")).unwrap();
        assert!(place(&project, "a.txt", b"x").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // A link in place of the file itself counts as taken, and is left alone.
        std::fs::remove_file(project.join(".kip/uploads")).unwrap();
        std::fs::create_dir_all(project.join(".kip/uploads")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("b.txt"), project.join(".kip/uploads/b.txt"))
            .unwrap();
        assert_eq!(place(&project, "b.txt", b"x").unwrap(), "b 2.txt");
        assert!(!elsewhere.join("b.txt").exists());
    }

    #[test]
    fn pictures_become_image_input_or_a_note() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let c = conv(&paths);
        let mut history = Vec::new();
        for i in 0..6 {
            let p = store(&paths, &c, &format!("p{i}.jpg"), None, JPEG).unwrap();
            let sent = send(&paths, &c, take(&paths, &c, &[p.id]).unwrap(), None);
            let atts: Vec<Value> = sent.iter().map(Meta::public).collect();
            history.push(model_message(&paths, &c, &format!("look {i}"), &atts));
            history.push(json!({"role": "assistant", "content": "ok"}));
        }
        let text = history[0]["content"].as_str().unwrap();
        assert!(
            text.starts_with("look 0\n\n[The person attached:\n- p0.jpg (picture, 11 bytes)"),
            "{text}"
        );

        let (out, any) = for_model(&paths, &history, true);
        assert!(any);
        assert!(out.iter().all(|m| m.get(IMAGES_KEY).is_none()));
        let with_image: Vec<usize> = (0..out.len())
            .filter(|i| out[*i]["content"].is_array())
            .collect();
        assert_eq!(with_image, [4, 6, 8, 10], "the newest four");
        let url = out[10]["content"][1]["image_url"]["url"].as_str().unwrap();
        assert_eq!(url, format!("data:image/jpeg;base64,{}", base64(JPEG)));
        assert!(out[0]["content"]
            .as_str()
            .unwrap()
            .contains("Not shown to you here: p0.jpg"));

        let (out, any) = for_model(&paths, &history, false);
        assert!(!any);
        assert!(out.iter().all(|m| m["content"].is_string()));
        assert!(out[10]["content"]
            .as_str()
            .unwrap()
            .contains("can't see pictures"));
    }

    #[test]
    fn small_text_files_are_put_in_the_message() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let c = conv(&paths);
        let a = store(&paths, &c, "todo.md", None, b"- buy milk\n").unwrap();
        let sent = send(&paths, &c, take(&paths, &c, &[a.id]).unwrap(), None);
        let atts: Vec<Value> = sent.iter().map(Meta::public).collect();
        let m = model_message(&paths, &c, "", &atts);
        let text = m["content"].as_str().unwrap();
        assert!(
            text.starts_with(
                "[The person attached:\n- todo.md (file, 11 bytes), not saved in a project folder"
            ),
            "{text}"
        );
        assert!(
            text.contains("The text of todo.md:\n```\n- buy milk\n\n```"),
            "{text}"
        );
        assert!(m.get(IMAGES_KEY).is_none());
    }

    #[test]
    fn videos_are_known_by_their_bytes() {
        assert_eq!(
            sniff_video(b"\0\0\0\x18ftypisom\0\0\0\0"),
            Some("video/mp4")
        );
        assert_eq!(
            sniff_video(b"\0\0\0\x14ftypqt  \0\0\0\0"),
            Some("video/quicktime")
        );
        assert_eq!(
            sniff_video(b"\x1a\x45\xdf\xa3\x01\0\0\0"),
            Some("video/webm")
        );
        // A HEIC photo has an ftyp box too, and stays a picture.
        assert_eq!(sniff_video(b"\0\0\0\x18ftypheic\0\0"), None);
        assert_eq!(sniff_video(b"hello"), None);
    }

    #[test]
    fn agent_paths_stay_in_the_project_folder() {
        assert_eq!(project_path("/work/shots/a.png").unwrap(), "shots/a.png");
        assert_eq!(project_path("./a.png").unwrap(), "a.png");
        assert_eq!(project_path("shots//./a.png").unwrap(), "shots/a.png");
        assert!(project_path("/etc/passwd").is_err());
        assert!(project_path("~/a").is_err());
        assert!(project_path("../a").is_err());
        assert!(project_path("a/../../b").is_err());
        assert!(project_path("").is_err());
        assert!(project_path("/work/").is_err());
    }

    #[test]
    fn the_agent_sends_files_from_the_project_folder_only() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path().join("home"));
        let c = conv(&paths);
        let project = d.path().join("project");
        std::fs::create_dir_all(project.join("shots")).unwrap();
        std::fs::write(project.join("shots/page.png"), b"\x89PNG\r\n\x1a\n0000").unwrap();
        std::fs::write(project.join("clip.mp4"), b"\0\0\0\x18ftypisom\0\0\0\0").unwrap();
        std::fs::write(project.join("id_ed25519"), b"x").unwrap();
        std::fs::write(d.path().join("outside.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(d.path().join("outside.txt"), project.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(d.path(), project.join("up")).unwrap();

        let shot = from_project(&paths, &c, &project, "/work/shots/page.png").unwrap();
        assert_eq!(
            (shot.kind.as_str(), shot.name.as_str()),
            ("image", "page.png")
        );
        assert_eq!(shot.path.as_deref(), Some("shots/page.png"));
        assert!(shot.sent);
        assert_eq!(
            data(&paths, &c, &shot.id).unwrap().1,
            b"\x89PNG\r\n\x1a\n0000"
        );

        let clip = from_project(&paths, &c, &project, "clip.mp4").unwrap();
        assert_eq!(
            (clip.kind.as_str(), clip.mime.as_str()),
            ("video", "video/mp4")
        );

        let missing = from_project(&paths, &c, &project, "nope.png").unwrap_err();
        assert!(missing.contains("no file nope.png"), "{missing}");
        let key = from_project(&paths, &c, &project, "id_ed25519").unwrap_err();
        assert!(key.contains("private key"), "{key}");
        let link = from_project(&paths, &c, &project, "link.txt").unwrap_err();
        assert!(link.contains("link"), "{link}");
        assert!(from_project(&paths, &c, &project, "up/outside.txt").is_err());
        assert!(from_project(&paths, &c, &project, "../outside.txt").is_err());
        assert!(from_project(&paths, &c, &project, "shots").is_err());
    }

    #[test]
    fn stage_agy_images_enforces_conv_validation_nofollow_caps_and_cleanup() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let c = conv(&paths);

        // Store 5 valid JPEGs; only the newest MAX_MODEL_IMAGES (4) should be staged.
        let mut att_metas = Vec::new();
        for i in 0..5 {
            let m = store(&paths, &c, &format!("pic{i}.jpg"), Some("image/jpeg"), JPEG).unwrap();
            att_metas.push(m);
        }

        // Replace sym.jpg's data with a symlink to verify O_NOFOLLOW rejects it.
        let sym_att = store(&paths, &c, "sym.jpg", Some("image/jpeg"), JPEG).unwrap();
        let sym_data = dir(&paths, &c).join(&sym_att.id).join("data");
        std::fs::remove_file(&sym_data).unwrap();
        let secret = d.path().join("outside.jpg");
        std::fs::write(&secret, JPEG).unwrap();
        std::os::unix::fs::symlink(&secret, &sym_data).unwrap();

        // Invalid conv ("../escape") must be ignored completely.
        let bad_conv_msg = json!({
            "role": "user",
            "content": "bad conv",
            IMAGES_KEY: {
                "conv": "../escape",
                "images": [{"id": att_metas[0].id, "type": "image/jpeg", "size": JPEG.len(), "name": "pic0.jpg"}]
            }
        });
        let staged_bad = stage_agy_images(&paths, &[bad_conv_msg]);
        assert!(staged_bad.files.is_empty());
        assert!(staged_bad.extra_dirs.is_empty());

        // Oversized metadata (> MAX_MODEL_IMAGE_BYTES) must be skipped.
        let oversized_msg = json!({
            "role": "user",
            "content": "huge",
            IMAGES_KEY: {
                "conv": c,
                "images": [{"id": att_metas[0].id, "type": "image/jpeg", "size": MAX_MODEL_IMAGE_BYTES + 1, "name": "huge.jpg"}]
            }
        });
        let staged_big = stage_agy_images(&paths, &[oversized_msg]);
        assert!(staged_big.files.is_empty());

        // Symlinked attachment must be skipped via O_NOFOLLOW.
        let sym_msg = json!({
            "role": "user",
            "content": "sym",
            IMAGES_KEY: {
                "conv": c,
                "images": [{"id": sym_att.id, "type": "image/jpeg", "size": JPEG.len(), "name": "sym.jpg"}]
            }
        });
        let staged_sym = stage_agy_images(&paths, &[sym_msg]);
        assert!(staged_sym.files.is_empty());

        // 5 valid images -> capped at MAX_MODEL_IMAGES (4), newest ones kept, staged into
        // a per-turn tempdir (never sessions/<conv>/attachments), and removed on drop.
        let imgs_json: Vec<Value> = att_metas
            .iter()
            .map(|m| json!({"id": m.id, "type": m.mime, "size": m.size, "name": m.name}))
            .collect();
        let valid_msg = json!({
            "role": "user",
            "content": "five pics",
            IMAGES_KEY: {"conv": c, "images": imgs_json}
        });
        let stage_dir_path;
        {
            let staged = stage_agy_images(&paths, &[valid_msg]);
            assert_eq!(staged.files.len(), MAX_MODEL_IMAGES);
            assert_eq!(staged.extra_dirs.len(), 1);
            stage_dir_path = staged.extra_dirs[0].clone();
            assert!(stage_dir_path.is_dir());
            assert_ne!(stage_dir_path, dir(&paths, &c));
            let names: Vec<&str> = staged.files.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, vec!["pic1.jpg", "pic2.jpg", "pic3.jpg", "pic4.jpg"]);
            for (_, p) in &staged.files {
                assert!(p.starts_with(&stage_dir_path));
                assert!(p.is_file());
            }
        }
        // Per-turn tempdir must be cleaned up automatically on drop.
        assert!(!stage_dir_path.exists());
    }
}
