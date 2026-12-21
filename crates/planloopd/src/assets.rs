//! What a conversation holds besides its words, for Kip's conversation inspector:
//! `GET /v1/conversations/{id}/assets` and the `assets.updated` event.
//!
//! Everything is read from the conversation's own trace (the log of record), never from a
//! listing of the project folder, which is shared by every conversation:
//!
//! - **Media and files.** `upload`: the attachments on the person's messages. `generated`:
//!   files the agent sent (`file` events from `user.send_file`), attachments on assistant
//!   messages, and what the agent showed with `user.show` (`preview` events). `workspace`:
//!   project files a tool call wrote (`file.change` events with `root: "project"`). A
//!   `file.change` without `root` is planloopd's own plan file, under the planloop home; those
//!   are internal and never listed. Files without a downloadable attachment copy (previews,
//!   workspace files) are listed only while they still exist in the project folder as plain
//!   files (their size comes from there), and never when a part of their path starts with `.`
//!   (`.kip/uploads` copies of uploads, `.git`, `.env`).
//! - **Links.** `http(s)` links in the person's messages, the agent's replies and the captions
//!   of files it sent, and tool results: markdown `[title](url)` (and `![alt](url)`), bare URLs
//!   and `<url>` autolinks. Other schemes (`file://`, `mailto:`) are ignored.
//!
//! Ids are derived, so they are the same on every call: a trace event has no message id, so
//! `message_id` is `msg_<seq>` (the event's `seq` in the trace); a file is `asset_` + FNV-1a
//! of its project-relative path when it has one, else `asset_<att id>`; a link is
//! `link_` + FNV-1a of its normalized URL.
//!
//! Order and duplicates: newest first (trace order; items of one event keep their order in
//! it). Files are the same file when they share the attachment id or the project-relative
//! path, links when their normalized URLs match ([normalize]); the newest occurrence is kept,
//! with an older markdown title when the newest has none. At most [MAX_ITEMS] of each.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::attachments;
use crate::paths::Paths;
use crate::util::fnv_hex;

/// The most files, and the most links, one answer lists (the newest).
pub const MAX_ITEMS: usize = 1000;

/// Where the collector looks things up.
pub struct Ctx<'a> {
    pub paths: &'a Paths,
    pub conv: &'a str,
    /// The project folder (`exeat.project_folder()`), when one is configured.
    pub project: Option<PathBuf>,
}

/// One file entry, with the keys that make two entries the same file.
#[derive(Debug, Clone)]
pub struct FileItem {
    pub keys: Vec<String>,
    pub json: Value,
}

/// One link entry, keyed by its normalized URL.
#[derive(Debug, Clone)]
pub struct LinkItem {
    pub key: String,
    pub json: Value,
}

/// The conversation's media, files and links, deduplicated, newest first.
#[derive(Debug, Default, Clone)]
pub struct Assets {
    pub files: Vec<FileItem>,
    pub links: Vec<LinkItem>,
}

impl Assets {
    /// Every key already listed, for telling what a new event adds.
    pub fn seen(&self) -> Seen {
        Seen {
            files: self
                .files
                .iter()
                .flat_map(|f| f.keys.iter().cloned())
                .collect(),
            links: self.links.iter().map(|l| l.key.clone()).collect(),
        }
    }
}

/// The keys of what a conversation already lists (see [Seen::add]).
#[derive(Debug, Default, Clone)]
pub struct Seen {
    files: HashSet<String>,
    links: HashSet<String>,
}

impl Seen {
    /// What `ev` adds that is not listed yet, as the GET answer would show it; the keys are
    /// remembered, so it is reported once.
    pub fn add(&mut self, ev: &Value, ctx: &Ctx) -> (Vec<Value>, Vec<Value>) {
        let (files, links) = event_items(ev, ctx);
        let mut new_files = Vec::new();
        for f in files {
            if f.keys.iter().any(|k| self.files.contains(k)) {
                continue;
            }
            self.files.extend(f.keys.iter().cloned());
            new_files.push(f.json);
        }
        let mut new_links = Vec::new();
        for l in links {
            if self.links.insert(l.key.clone()) {
                new_links.push(l.json);
            }
        }
        (new_files, new_links)
    }
}

/// Could `ev` hold media, files or links? A cheap check before anything is read.
pub fn may_hold_assets(ev: &Value) -> bool {
    let has_link = |k: &str| {
        ev[k]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("http"))
    };
    let has_atts = ev["attachments"].as_array().is_some_and(|a| !a.is_empty());
    match ev["type"].as_str() {
        Some("message") => {
            (ev["role"] == "user" || ev["role"] == "assistant") && (has_atts || has_link("content"))
        }
        Some("file") => has_atts || has_link("content"),
        Some("tool.result") => has_link("summary"),
        Some("file.change") => ev["root"] == "project",
        Some("preview") => ev["path"].is_string(),
        _ => false,
    }
}

/// Everything in `trace`, deduplicated, newest first, at most [MAX_ITEMS] of each.
pub fn collect(trace: &[Value], ctx: &Ctx) -> Assets {
    let mut out = Assets::default();
    let mut file_keys: HashSet<String> = HashSet::new();
    let mut link_at: HashMap<String, usize> = HashMap::new();
    for ev in trace.iter().rev() {
        if !may_hold_assets(ev) {
            continue;
        }
        let (files, links) = event_items(ev, ctx);
        for f in files {
            if f.keys.iter().any(|k| file_keys.contains(k)) {
                continue;
            }
            file_keys.extend(f.keys.iter().cloned());
            out.files.push(f);
        }
        for l in links {
            match link_at.get(&l.key) {
                Some(&i) => {
                    // An older occurrence's markdown title, when the newest has none.
                    let kept = &mut out.links[i].json;
                    if kept.get("title").is_none() {
                        if let Some(t) = l.json.get("title") {
                            kept["title"] = t.clone();
                        }
                    }
                }
                None => {
                    link_at.insert(l.key.clone(), out.links.len());
                    out.links.push(l);
                }
            }
        }
    }
    out
}

/// The files and links one trace event holds, in their order in it (not deduplicated).
pub fn event_items(ev: &Value, ctx: &Ctx) -> (Vec<FileItem>, Vec<LinkItem>) {
    let mut files = Vec::new();
    let mut links = Vec::new();
    if !may_hold_assets(ev) {
        return (files, links);
    }
    let common = |m: &mut Map<String, Value>| {
        if let Some(seq) = ev["seq"].as_u64() {
            m.insert("message_id".into(), json!(format!("msg_{seq}")));
        }
        if let Some(run) = ev["run"].as_str().filter(|r| !r.is_empty()) {
            m.insert("run_id".into(), json!(run));
        }
        m.insert("created_at".into(), ev["ts"].clone());
    };
    let mut text_links = |text: &str, sender: &str| {
        for (url, title) in extract_links(text) {
            let Some(key) = normalize(&url) else {
                continue;
            };
            let Some(domain) = domain(&url) else {
                continue;
            };
            let mut m = Map::new();
            m.insert(
                "id".into(),
                json!(format!("link_{}", fnv_hex(key.as_bytes()))),
            );
            m.insert("url".into(), json!(url));
            m.insert("domain".into(), json!(domain));
            if let Some(t) = title {
                m.insert("title".into(), json!(t));
            }
            m.insert("sender".into(), json!(sender));
            common(&mut m);
            links.push(LinkItem {
                key,
                json: Value::Object(m),
            });
        }
    };
    let ty = ev["type"].as_str().unwrap_or("");
    match ty {
        "message" | "file" => {
            let user = ty == "message" && ev["role"] == "user";
            let sender = if user { "user" } else { "assistant" };
            if let Some(text) = ev["content"].as_str() {
                text_links(text, sender);
            }
            let source = if user { "upload" } else { "generated" };
            for a in ev["attachments"].as_array().into_iter().flatten() {
                if let Some(mut f) = attachment_item(a, source, ctx) {
                    if let Value::Object(m) = &mut f.json {
                        common(m);
                    }
                    files.push(f);
                }
            }
        }
        "tool.result" => {
            if let Some(text) = ev["summary"].as_str() {
                text_links(text, "tool");
            }
        }
        "file.change" | "preview" => {
            let source = if ty == "preview" {
                "generated"
            } else {
                "workspace"
            };
            if let Some(mut f) = ev["path"]
                .as_str()
                .and_then(|p| project_item(p, source, ctx))
            {
                if let Value::Object(m) = &mut f.json {
                    common(m);
                }
                files.push(f);
            }
        }
        _ => {}
    }
    (files, links)
}

/// `image` for pictures, `pdf` for PDFs, else `file`.
pub fn kind_of(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime == "application/pdf" {
        "pdf"
    } else {
        "file"
    }
}

/// A file's type by its name, for files that have no attachment record.
fn type_by_name(name: &str) -> String {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let t = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return attachments::type_by_name(name),
    };
    t.to_string()
}

/// The metadata of `rel` under `project`, only when it is a plain file reached without
/// following a symlink: every folder on the way and the file itself are checked with
/// `symlink_metadata`, so a file behind a symlinked parent folder is refused.
pub(crate) fn plain_project_file(project: &Path, rel: &str) -> Option<std::fs::Metadata> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = project.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        let last = i + 1 == parts.len();
        if meta.file_type().is_symlink() {
            return None;
        }
        if last {
            return meta.file_type().is_file().then_some(meta);
        }
        if !meta.is_dir() {
            return None;
        }
    }
    None
}

/// A project-relative path that stays inside the folder: no `..`, not absolute, no NUL.
fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.contains('\0')
        && rel
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// An attachment record from a `message` or `file` event.
fn attachment_item(a: &Value, source: &str, ctx: &Ctx) -> Option<FileItem> {
    let id = a["id"].as_str().filter(|id| attachments::valid_id(id))?;
    let name = a["name"].as_str().unwrap_or(id);
    let mime = a["type"].as_str().unwrap_or("application/octet-stream");
    let mut m = Map::new();
    // By path when the file has one, so the id stays the same when the same project file
    // later shows up as a workspace change (or the other way round).
    let id_key = a["path"]
        .as_str()
        .filter(|r| safe_rel(r))
        .map(|r| fnv_hex(r.as_bytes()))
        .unwrap_or_else(|| id.to_string());
    m.insert("id".into(), json!(format!("asset_{id_key}")));
    m.insert("kind".into(), json!(kind_of(mime)));
    m.insert("source".into(), json!(source));
    m.insert("name".into(), json!(name));
    m.insert("mime_type".into(), json!(mime));
    m.insert("size_bytes".into(), json!(a["size"].as_u64().unwrap_or(0)));
    let mut keys = vec![format!("att:{id}")];
    if let Some(rel) = a["path"].as_str().filter(|r| safe_rel(r)) {
        m.insert("relative_path".into(), json!(rel));
        if let Some(p) = &ctx.project {
            m.insert(
                "absolute_path".into(),
                json!(p.join(rel).display().to_string()),
            );
        }
        keys.push(format!("path:{rel}"));
    }
    let data = ctx
        .paths
        .conv_dir(ctx.conv)
        .join("attachments")
        .join(id)
        .join("data");
    if data.is_file() {
        m.insert(
            "url".into(),
            json!(format!("/v1/conversations/{}/attachments/{id}", ctx.conv)),
        );
    }
    Some(FileItem {
        keys,
        json: Value::Object(m),
    })
}

/// A file in the project folder named by a `preview` or `file.change` event: listed only
/// while it is a plain file there, and never a hidden one.
fn project_item(rel: &str, source: &str, ctx: &Ctx) -> Option<FileItem> {
    let rel = rel.strip_prefix("./").unwrap_or(rel);
    if !safe_rel(rel) || rel.split('/').any(|p| p.starts_with('.')) {
        return None;
    }
    let project = ctx.project.as_ref()?;
    let meta = plain_project_file(project, rel)?;
    let abs = project.join(rel);
    let name = file_name(rel);
    let mime = type_by_name(name);
    let mut m = Map::new();
    m.insert(
        "id".into(),
        json!(format!("asset_{}", fnv_hex(rel.as_bytes()))),
    );
    m.insert("kind".into(), json!(kind_of(&mime)));
    m.insert("source".into(), json!(source));
    m.insert("name".into(), json!(name));
    m.insert("mime_type".into(), json!(mime));
    m.insert("size_bytes".into(), json!(meta.len()));
    m.insert("relative_path".into(), json!(rel));
    m.insert("absolute_path".into(), json!(abs.display().to_string()));
    Some(FileItem {
        keys: vec![format!("path:{rel}")],
        json: Value::Object(m),
    })
}

/// Does `entry` pass the `kind` and `q` filters of `GET …/assets`? `q` is lowercase.
pub fn file_matches(entry: &Value, kind: Option<&str>, q: Option<&str>) -> bool {
    if kind.is_some_and(|k| entry["kind"] != k) {
        return false;
    }
    q.is_none_or(|q| {
        ["name", "mime_type", "relative_path"].iter().any(|k| {
            entry[*k]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains(q))
        })
    })
}

/// Does `entry` pass the `q` filter? `q` is lowercase.
pub fn link_matches(entry: &Value, q: Option<&str>) -> bool {
    q.is_none_or(|q| {
        ["url", "domain", "title"].iter().any(|k| {
            entry[*k]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains(q))
        })
    })
}

// ---------- links ----------

/// Where an `http://` or `https://` URL starts at byte `i`, its scheme's length.
fn scheme_at(b: &[u8], i: usize) -> Option<usize> {
    let starts = |s: &[u8]| b.len() >= i + s.len() && b[i..i + s.len()].eq_ignore_ascii_case(s);
    if starts(b"https://") {
        Some(8)
    } else if starts(b"http://") {
        Some(7)
    } else {
        None
    }
}

/// Characters that end a bare URL.
fn ends_url(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '`' | '…' | '{' | '}')
}

/// Drops trailing punctuation and unbalanced closing brackets: `https://a.b/x).` → `…/x`.
/// Linear: the bracket counts are taken once, then kept as the end moves back.
fn trim_url(url: &str) -> &str {
    let b = url.as_bytes();
    let (mut open_p, mut close_p, mut open_b, mut close_b) = (0usize, 0usize, 0usize, 0usize);
    for &c in b {
        match c {
            b'(' => open_p += 1,
            b')' => close_p += 1,
            b'[' => open_b += 1,
            b']' => close_b += 1,
            _ => {}
        }
    }
    let mut end = b.len();
    while end > 0 {
        match b[end - 1] {
            b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'"' | b'*' => end -= 1,
            b')' if close_p > open_p => {
                end -= 1;
                close_p -= 1;
            }
            b']' if close_b > open_b => {
                end -= 1;
                close_b -= 1;
            }
            _ => break,
        }
    }
    &url[..end]
}

/// The URL's authority (`user@host:port`), if it has a host.
fn authority(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..end];
    let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = if host.starts_with('[') {
        &host[..host.find(']').map_or(host.len(), |i| i + 1)]
    } else {
        host.split(':').next().unwrap_or(host)
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    Some((scheme, auth, host))
}

/// The host, lowercased, without a leading `www.`.
pub fn domain(url: &str) -> Option<String> {
    let (_, _, host) = authority(url)?;
    let host = host.to_ascii_lowercase();
    Some(
        host.strip_prefix("www.")
            .map(str::to_string)
            .unwrap_or(host),
    )
}

/// The key two links are the same by: scheme and authority lowercased, the `#fragment`
/// dropped, and a bare origin's trailing `/` dropped. None for a URL with no host.
pub fn normalize(url: &str) -> Option<String> {
    let (scheme, auth, _) = authority(url)?;
    let rest = &url[scheme.len() + 3 + auth.len()..];
    let rest = rest.split('#').next().unwrap_or("");
    let rest = if rest == "/" { "" } else { rest };
    Some(format!(
        "{}://{}{rest}",
        scheme.to_ascii_lowercase(),
        auth.to_ascii_lowercase()
    ))
}

/// For every byte, the next index `>= i` holding a matching byte (`len` when there is none).
fn next_byte(b: &[u8], which: impl Fn(u8) -> bool) -> Vec<usize> {
    let mut out = vec![b.len(); b.len() + 1];
    for i in (0..b.len()).rev() {
        out[i] = if which(b[i]) { i } else { out[i + 1] };
    }
    out
}

/// Positions computed once so markdown link parsing is linear and needs no recursion: each
/// `[` knows its matching `]`, and destinations and quoted titles find their ends by lookup.
struct MdIndex {
    /// The matching `]` of the `[` at this index, if it has one in its paragraph.
    close: Vec<Option<usize>>,
    /// The next `>` at or after the index.
    next_gt: Vec<usize>,
    /// The next `"` at or after the index.
    next_quote: Vec<usize>,
    /// The next ASCII whitespace at or after the index.
    next_ws: Vec<usize>,
    /// From the index, the first `)` at depth 0 of a destination, before any whitespace.
    dest_close: Vec<usize>,
}

impl MdIndex {
    fn new(text: &str) -> Self {
        let b = text.as_bytes();
        let n = b.len();
        // Matching brackets with a stack. A blank line ends a title, so every `[` still open
        // before one stays unmatched.
        let mut close = vec![None; n];
        let mut stack: Vec<usize> = Vec::new();
        for i in 0..n {
            if b[i] == b'\n' && i > 0 && b[i - 1] == b'\n' {
                stack.clear();
            }
            match b[i] {
                b'[' => stack.push(i),
                b']' => {
                    if let Some(open) = stack.pop() {
                        close[open] = Some(i);
                    }
                }
                _ => {}
            }
        }
        // A destination ends at whitespace or at the first `)` that closes it: the first `)`
        // at or after the start whose balance (opens minus closes before it) equals the
        // balance at the start.
        let mut balance = vec![0i64; n + 1];
        for i in 0..n {
            balance[i + 1] = balance[i]
                + match b[i] {
                    b'(' => 1,
                    b')' => -1,
                    _ => 0,
                };
        }
        let mut dest_close = vec![n; n + 1];
        let mut nearest: HashMap<i64, usize> = HashMap::new();
        for s in (0..n).rev() {
            if b[s].is_ascii_whitespace() {
                nearest.clear();
                continue;
            }
            if b[s] == b')' {
                nearest.insert(balance[s], s);
            }
            if let Some(&j) = nearest.get(&balance[s]) {
                dest_close[s] = j;
            }
        }
        Self {
            close,
            next_gt: next_byte(b, |c| c == b'>'),
            next_quote: next_byte(b, |c| c == b'"'),
            next_ws: next_byte(b, |c| c.is_ascii_whitespace()),
            dest_close,
        }
    }

    /// A markdown link whose `[` is at `i`: `(end, title start, title end, destination)`.
    fn link_at<'t>(&self, text: &'t str, i: usize) -> Option<(usize, usize, usize, &'t str)> {
        let b = text.as_bytes();
        let n = b.len();
        let close = self.close[i]?;
        if b.get(close + 1) != Some(&b'(') {
            return None;
        }
        let start = close + 2;
        let (dest, mut k) = if b.get(start) == Some(&b'<') {
            let gt = self.next_gt[(start + 1).min(n)];
            if gt >= n {
                return None;
            }
            (&text[start + 1..gt], gt + 1)
        } else {
            let end = self.next_ws[start.min(n)].min(self.dest_close[start.min(n)]);
            (&text[start..end], end)
        };
        let skip_spaces = |k: usize| {
            let rest = &b[k..];
            k + rest
                .iter()
                .take_while(|&&c| c == b' ' || c == b'\t')
                .count()
        };
        k = skip_spaces(k);
        if b.get(k) == Some(&b'"') {
            let q = self.next_quote[(k + 1).min(n)];
            if q >= n {
                return None;
            }
            k = skip_spaces(q + 1);
        }
        if b.get(k) != Some(&b')') {
            return None;
        }
        Some((k + 1, i + 1, close, dest))
    }
}

/// The `http(s)` links in `text`, in order: `(url, markdown title)`. Markdown links (and
/// images) give their title (alt text); bare URLs and `<url>` autolinks have none. Each URL
/// is found once, secrets are redacted, and other schemes are left out. Linear in the length
/// of `text`, with no recursion.
pub fn extract_links(text: &str) -> Vec<(String, Option<String>)> {
    let b = text.as_bytes();
    let n = b.len();
    let mut found: Vec<(usize, String, Option<String>)> = Vec::new();
    let mut covered: Vec<(usize, usize)> = Vec::new();
    if b.contains(&b'[') {
        let idx = MdIndex::new(text);
        // Ranges still to scan for markdown links. A title that holds markdown of its own
        // (`[![alt](img)](url)`) is scanned as a range of its own, iteratively.
        let mut ranges: Vec<(usize, usize)> = vec![(0, n)];
        while let Some((lo, hi)) = ranges.pop() {
            let mut i = lo;
            while i < hi {
                if b[i] != b'[' {
                    i += 1;
                    continue;
                }
                let at = i;
                let Some((end, ts, te, dest)) = idx.link_at(text, at).filter(|l| l.0 <= hi) else {
                    i = at + 1;
                    continue;
                };
                let start = if at > lo && b[at - 1] == b'!' {
                    at - 1
                } else {
                    at
                };
                covered.push((start, end));
                let dest = dest.trim();
                let title_text = &text[ts..te];
                let title = if title_text.contains("](") {
                    ranges.push((ts, te));
                    None
                } else {
                    Some(title_text.split_whitespace().collect::<Vec<_>>().join(" "))
                        .filter(|t| !t.is_empty())
                };
                if scheme_at(dest.as_bytes(), 0).is_some() && authority(dest).is_some() {
                    found.push((start, dest.to_string(), title));
                }
                i = end;
            }
        }
    }
    // Bare URLs and autolinks outside markdown links.
    covered.sort_unstable();
    let mut spans = covered.iter().peekable();
    let mut i = 0;
    while i < n {
        while spans.peek().is_some_and(|(_, e)| *e <= i) {
            spans.next();
        }
        if let Some(&&(s, e)) = spans.peek() {
            if s <= i {
                i = e;
                continue;
            }
        }
        let Some(_) = scheme_at(b, i) else {
            i += 1;
            continue;
        };
        if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'/') {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        let angled = i > 0 && b[i - 1] == b'<';
        let len = if angled {
            rest.find(|c: char| c == '>' || c.is_whitespace())
                .unwrap_or(rest.len())
        } else {
            rest.find(ends_url).unwrap_or(rest.len())
        };
        let url = if angled {
            &rest[..len]
        } else {
            trim_url(&rest[..len])
        };
        if authority(url).is_some() {
            found.push((i, url.to_string(), None));
        }
        i += len.max(1);
    }
    found.sort_by_key(|(at, _, _)| *at);
    found
        .into_iter()
        .map(|(_, url, title)| (planloop_contract::redact_secrets(&url), title))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn urls(text: &str) -> Vec<String> {
        extract_links(text).into_iter().map(|(u, _)| u).collect()
    }

    #[test]
    fn markdown_and_bare_links() {
        let got = extract_links(
            "See [the docs](https://docs.rs/serde) and https://github.com/rust-lang/rust.",
        );
        assert_eq!(
            got,
            vec![
                (
                    "https://docs.rs/serde".to_string(),
                    Some("the docs".to_string())
                ),
                ("https://github.com/rust-lang/rust".to_string(), None),
            ]
        );
    }

    #[test]
    fn trailing_punctuation_and_brackets() {
        assert_eq!(urls("Go to https://a.com/x."), ["https://a.com/x"]);
        assert_eq!(urls("(see https://a.com/x)"), ["https://a.com/x"]);
        assert_eq!(urls("[https://a.com/x]"), ["https://a.com/x"]);
        assert_eq!(urls("really? https://a.com/x?!"), ["https://a.com/x"]);
        assert_eq!(urls("'https://a.com/x'"), ["https://a.com/x"]);
        assert_eq!(urls("\"https://a.com/x\";"), ["https://a.com/x"]);
        assert_eq!(urls("https://a.com/x:, and"), ["https://a.com/x"]);
        // Balanced parentheses belong to the URL.
        assert_eq!(
            urls("https://en.wikipedia.org/wiki/Rust_(programming_language)."),
            ["https://en.wikipedia.org/wiki/Rust_(programming_language)"]
        );
        assert_eq!(
            urls("(https://en.wikipedia.org/wiki/Rust_(language))"),
            ["https://en.wikipedia.org/wiki/Rust_(language)"]
        );
        assert_eq!(
            urls("[wiki](https://en.wikipedia.org/wiki/Rust_(language))"),
            ["https://en.wikipedia.org/wiki/Rust_(language)"]
        );
    }

    #[test]
    fn other_schemes_are_ignored() {
        assert!(
            urls("[x](file:///Users/me/a.csv) file:///tmp/b mailto:a@b.c ftp://x.y").is_empty()
        );
        assert!(urls("https:// nothing").is_empty());
        assert!(urls("xhttps://a.com").is_empty());
    }

    #[test]
    fn each_url_once() {
        assert_eq!(
            extract_links("![chart](https://img.example.com/c.png)"),
            vec![(
                "https://img.example.com/c.png".to_string(),
                Some("chart".to_string())
            )]
        );
        assert_eq!(
            urls("[https://a.com](https://a.com) <https://b.com/p?q=1>."),
            ["https://a.com", "https://b.com/p?q=1"]
        );
        assert_eq!(
            extract_links("[![badge](https://img.shields.io/x.svg)](https://ci.example.com/run)"),
            vec![
                ("https://ci.example.com/run".to_string(), None),
                (
                    "https://img.shields.io/x.svg".to_string(),
                    Some("badge".to_string())
                ),
            ]
        );
        assert_eq!(
            extract_links("[a site](<https://a.com/with space> \"Title\")"),
            vec![(
                "https://a.com/with space".to_string(),
                Some("a site".to_string())
            )]
        );
    }

    #[test]
    fn a_cut_summary_ends_the_url() {
        assert_eq!(
            urls("fetched https://a.com/very/lo…"),
            ["https://a.com/very/lo"]
        );
        assert_eq!(urls("HTTPS://A.com/X"), ["HTTPS://A.com/X"]);
    }

    #[test]
    fn domains_and_normalization() {
        assert_eq!(
            domain("https://WWW.GitHub.com:443/x").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            domain("http://user:pw@Example.org/").as_deref(),
            Some("example.org")
        );
        assert_eq!(domain("http://[::1]:8080/").as_deref(), Some("[::1]"));
        assert_eq!(
            normalize("HTTPS://GitHub.com/").as_deref(),
            Some("https://github.com")
        );
        assert_eq!(
            normalize("https://github.com#top").as_deref(),
            Some("https://github.com")
        );
        assert_eq!(
            normalize("https://github.com/Org/Repo/#readme").as_deref(),
            Some("https://github.com/Org/Repo/")
        );
        assert_eq!(normalize("https://"), None);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of("image/png"), "image");
        assert_eq!(kind_of("application/pdf"), "pdf");
        assert_eq!(kind_of("text/plain"), "file");
        assert_eq!(type_by_name("a.PNG"), "image/png");
        assert_eq!(type_by_name("report.pdf"), "application/pdf");
    }

    #[test]
    fn deeply_nested_brackets_do_not_overflow_the_stack() {
        // Review regression: this aborted a release build with a stack overflow at n = 7000.
        let n = 10_000;
        let text = format!("{}a{}", "[".repeat(n), "](https://a.b)".repeat(n));
        let got = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || extract_links(&text).len())
            .unwrap()
            .join()
            .unwrap();
        // Every `](https://a.b)` closes one `[`; the point is that it returns at all.
        assert_eq!(got, n);
    }

    #[test]
    fn pathological_64kb_inputs_are_extracted_quickly() {
        let kb = 64 * 1024;
        let cases = [
            "[".repeat(kb),
            "](".repeat(kb / 2),
            "[a](https://a.b/c) ".repeat(kb / 18),
            format!("https://a.b/{}", ")".repeat(kb)),
            format!("https://a.b/x{}", ")]".repeat(kb / 2)),
            "[a](<".repeat(kb / 5),
            "[a](b \"".repeat(kb / 7),
            "<https://a.b ".repeat(kb / 12),
            "![a](https://i.x/y.png)".repeat(kb / 23),
        ];
        for (i, text) in cases.iter().enumerate() {
            let t0 = std::time::Instant::now();
            let _ = extract_links(text);
            let took = t0.elapsed();
            assert!(
                took < std::time::Duration::from_secs(1),
                "case {i} ({} bytes) took {took:?}",
                text.len()
            );
        }
    }

    #[test]
    fn files_behind_a_symlinked_parent_folder_are_refused() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        std::fs::create_dir(project.path().join("real")).unwrap();
        std::fs::write(project.path().join("real/ok.txt"), b"ok").unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("linked")).unwrap();
        std::os::unix::fs::symlink(project.path().join("real"), project.path().join("inner"))
            .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            project.path().join("real/leaf.txt"),
        )
        .unwrap();
        assert!(plain_project_file(project.path(), "real/ok.txt").is_some());
        assert!(plain_project_file(project.path(), "linked/secret.txt").is_none());
        assert!(plain_project_file(project.path(), "inner/ok.txt").is_none());
        assert!(plain_project_file(project.path(), "real/leaf.txt").is_none());
    }
}
