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
//! `message_id` is `msg_<seq>` (the event's `seq` in the trace); a file is `asset_<att id>`
//! when it has an attachment, else `asset_` + FNV-1a of its project-relative path; a link is
//! `link_` + FNV-1a of its normalized URL.
//!
//! Order and duplicates: newest first (trace order; items of one event keep their order in
//! it). Files are the same file when they share the attachment id or the project-relative
//! path, links when their normalized URLs match ([normalize]); the newest occurrence is kept,
//! with an older markdown title when the newest has none. At most [MAX_ITEMS] of each.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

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
    out.files.truncate(MAX_ITEMS);
    out.links.truncate(MAX_ITEMS);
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
    m.insert("id".into(), json!(format!("asset_{id}")));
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
    let abs = project.join(rel);
    let meta = std::fs::symlink_metadata(&abs).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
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
fn trim_url(mut url: &str) -> &str {
    loop {
        let before = url.len();
        url = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"', '*']);
        for (open, close) in [('(', ')'), ('[', ']')] {
            if url.ends_with(close) && url.matches(close).count() > url.matches(open).count() {
                url = &url[..url.len() - 1];
            }
        }
        if url.len() == before {
            return url;
        }
    }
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

/// A markdown link at `i` (`[`): `(end of the whole link, title, destination)`. The title
/// may hold more markdown; the destination is what is in the parentheses, unchecked.
fn markdown_link_at(text: &str, i: usize) -> Option<(usize, String, String)> {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut j = i;
    let close = loop {
        match b.get(j)? {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break j;
                }
            }
            b'\n' if b.get(j + 1) == Some(&b'\n') => return None,
            _ => {}
        }
        j += 1;
    };
    if b.get(close + 1) != Some(&b'(') {
        return None;
    }
    let title = text[i + 1..close].to_string();
    let start = close + 2;
    let mut k = start;
    let dest = if b.get(k) == Some(&b'<') {
        let end = k + text[k..].find('>')?;
        let d = &text[k + 1..end];
        k = end + 1;
        d
    } else {
        let mut parens = 0usize;
        while let Some(&c) = b.get(k) {
            match c {
                b'(' => parens += 1,
                b')' if parens == 0 => break,
                b')' => parens -= 1,
                c if c.is_ascii_whitespace() => break,
                _ => {}
            }
            k += 1;
        }
        &text[start..k]
    };
    // An optional "title" after the destination, then the closing parenthesis.
    let rest = &text[k..];
    let trimmed = rest.trim_start_matches([' ', '\t']);
    let after = if let Some(q) = trimmed.strip_prefix('"') {
        let end = q.find('"')?;
        q[end + 1..].trim_start_matches([' ', '\t'])
    } else {
        trimmed
    };
    if !after.starts_with(')') {
        return None;
    }
    let end = text.len() - after.len() + 1;
    Some((end, title, dest.to_string()))
}

/// The `http(s)` links in `text`, in order: `(url, markdown title)`. Markdown links (and
/// images) give their title (alt text); bare URLs and `<url>` autolinks have none. Each URL
/// is found once, secrets are redacted, and other schemes are left out.
pub fn extract_links(text: &str) -> Vec<(String, Option<String>)> {
    let mut found: Vec<(usize, String, Option<String>)> = Vec::new();
    let mut covered: Vec<(usize, usize)> = Vec::new();
    markdown_links(text, 0, &mut found, &mut covered);
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if let Some(&(_, end)) = covered.iter().find(|(s, e)| (*s..*e).contains(&i)) {
            i = end;
            continue;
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

/// Markdown links in `text` (offsets from `base`), into `found`, their spans into `covered`.
fn markdown_links(
    text: &str,
    base: usize,
    found: &mut Vec<(usize, String, Option<String>)>,
    covered: &mut Vec<(usize, usize)>,
) {
    let mut i = 0;
    while let Some(off) = text[i..].find('[') {
        let at = i + off;
        let Some((end, title, dest)) = markdown_link_at(text, at) else {
            i = at + 1;
            continue;
        };
        let start = if at > 0 && text.as_bytes()[at - 1] == b'!' {
            at - 1
        } else {
            at
        };
        covered.push((base + start, base + end));
        let dest = dest.trim();
        // A title that is itself markdown (`[![alt](img)](url)`) gives its own links instead.
        let title = if title.contains("](") {
            markdown_links(&title, base + at + 1, found, covered);
            None
        } else {
            Some(title.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|t| !t.is_empty())
        };
        if scheme_at(dest.as_bytes(), 0).is_some() && authority(dest).is_some() {
            found.push((base + start, dest.to_string(), title));
        }
        i = end;
    }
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
}
