//! What the person changes about their conversations, kept beside the traces: a name they
//! gave one (or one the model suggested), and the order they keep the list in.
//!
//! The trace stays the log of record for what was said; these files only hold choices about
//! the list, so the derived index never needs them.
//!
//! - `sessions/<conv>/meta.json`: `{"title"?: "…", "auto_title"?: "…", "symbol"?: "…", "workspace"?: {…}}`.
//!   `title` is the person's own name and always wins; `auto_title` is the short name the
//!   model suggested after the first reply. Without either the list shows the first message.
//!   `workspace` is where the conversation's files live (`crate::workspace`):
//!   `{"kind": "isolated"}` or `{"kind": "project", "path": "/abs"}`. Conversations made
//!   before it existed have none and keep using the shared project folder.
//! - `sessions/order.json`: `{"order": ["conv_…", …]}`, the person's order, top first.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::util::atomic_write;

/// The longest name kept, in characters. Longer names are cut.
pub const TITLE_MAX: usize = 80;
/// The longest name the model may suggest, in characters and words; longer means it didn't
/// follow the prompt, and the first message stays the name.
const AUTO_TITLE_MAX_CHARS: usize = 60;
const AUTO_TITLE_MAX_WORDS: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_title: Option<String>,
    /// Its picture in the list, one of [`crate::symbols::SYMBOLS`], picked once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceMeta>,
    /// The folder the conversation's latest coding workflow ran in (canonical when it
    /// exists). After the person attaches or detaches a project, coding done in another
    /// folder doesn't make a message a follow-up there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding_folder: Option<String>,
}

/// Where a conversation's files live, as `meta.json` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum WorkspaceMeta {
    /// A folder of its own, `PLANLOOP_HOME/workspaces/<conv>`.
    Isolated,
    /// A configured project folder (`exeat.tools.project` or one of `exeat.projects`).
    Project { path: String },
}

impl Meta {
    /// A name the person gave or the model suggested.
    pub fn has_name(&self) -> bool {
        self.title.is_some() || self.auto_title.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.auto_title.is_none()
            && self.symbol.is_none()
            && self.workspace.is_none()
            && self.coding_folder.is_none()
    }
}

fn meta_path(paths: &Paths, conv: &str) -> PathBuf {
    paths.conv_dir(conv).join("meta.json")
}

fn order_path(paths: &Paths) -> PathBuf {
    paths.sessions().join("order.json")
}

/// A conversation's meta; empty when there is none or it can't be read.
pub fn read_meta(paths: &Paths, conv: &str) -> Meta {
    fs::read(meta_path(paths, conv))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Writes a conversation's meta, or removes the file when nothing is left in it. Never makes
/// the conversation's folder: a conversation deleted meanwhile stays deleted.
pub fn write_meta(paths: &Paths, conv: &str, meta: &Meta) -> std::io::Result<()> {
    let dir = paths.conv_dir(conv);
    if !dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("unknown conversation {conv}"),
        ));
    }
    let path = meta_path(paths, conv);
    if meta.is_empty() {
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => return Ok(()),
        }
    }
    let bytes = serde_json::to_vec_pretty(meta).map_err(std::io::Error::other)?;
    atomic_write(&path, &bytes)
}

/// The person's order, top first, as saved. Empty when never saved.
pub fn read_order(paths: &Paths) -> Vec<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        order: Vec<String>,
    }
    fs::read(order_path(paths))
        .ok()
        .and_then(|b| serde_json::from_slice::<File>(&b).ok())
        .map(|f| f.order)
        .unwrap_or_default()
}

pub fn write_order(paths: &Paths, order: &[String]) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "order": order }))
        .map_err(std::io::Error::other)?;
    atomic_write(&order_path(paths), &bytes)
}

/// The list in the person's order: conversations the saved order doesn't name yet come first,
/// newest first (`existing` is newest first), then the saved order. Ids that no longer exist
/// and repeats are dropped.
pub fn arrange(existing: &[String], saved: &[String]) -> Vec<String> {
    let mut out: Vec<String> = existing
        .iter()
        .filter(|id| !saved.contains(id))
        .cloned()
        .collect();
    for id in saved {
        if existing.contains(id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// A name the person typed, made fit for the list: one line, spaces squashed, at most
/// `TITLE_MAX` characters. `None` when nothing is left (which clears the name).
pub fn clean_title(text: &str) -> Option<String> {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        return None;
    }
    Some(
        one.chars()
            .take(TITLE_MAX)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

/// The model's suggested name, cleaned: thinking blocks, a "Title:" label, quotes, markup and
/// a trailing full stop go. `None` when it isn't a short name.
pub fn clean_auto_title(reply: &str) -> Option<String> {
    let mut text = reply.to_string();
    while let Some(start) = text.find("<think>") {
        match text[start..].find("</think>") {
            Some(end) => text.replace_range(start..start + end + "</think>".len(), ""),
            None => text.truncate(start),
        }
    }
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut t = line.trim();
    for label in ["title:", "Title:", "TITLE:"] {
        if let Some(rest) = t.strip_prefix(label) {
            t = rest.trim();
        }
    }
    let t = t
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '*' | '#' | '_' | '“' | '”' | '‘' | '’' | '«' | '»'
            ) || c.is_whitespace()
        })
        .trim_end_matches(['.', '!', '?', ':', ';', ',', '。']);
    let t = clean_title(t)?;
    let words = t.split_whitespace().count();
    if words == 0 || words > AUTO_TITLE_MAX_WORDS || t.chars().count() > AUTO_TITLE_MAX_CHARS {
        return None;
    }
    Some(t)
}

/// A short name made from the first message alone, for a chat no title model can name (one
/// answered by a coding agent subscription): its first sentence, without a greeting or a
/// "can you" in front, cut to a few words. `None` when nothing is left.
pub fn local_auto_title(first_message: &str) -> Option<String> {
    let line = first_message
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let end = line
        .char_indices()
        .find(|&(i, c)| {
            matches!(c, '?' | '!' | '。' | '？' | '！')
                || (c == '.' && line[i + 1..].starts_with(char::is_whitespace))
        })
        .map_or(line.len(), |(i, _)| i);
    let mut words: Vec<&str> = line[..end].split_whitespace().collect();
    const LEADS: &[&[&str]] = &[
        &["hey"],
        &["hi"],
        &["hello"],
        &["ok"],
        &["okay"],
        &["so"],
        &["kip"],
        &["please"],
        &["can", "you"],
        &["could", "you"],
        &["would", "you"],
        &["will", "you"],
        &["i", "want", "you", "to"],
        &["i'd", "like", "you", "to"],
        &["i", "need", "you", "to"],
        &["help", "me"],
        &["i", "want", "to"],
        &["i'd", "like", "to"],
        &["let's"],
    ];
    let bare = |w: &str| {
        w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
            .to_lowercase()
    };
    'strip: loop {
        for lead in LEADS {
            if words.len() > lead.len() && lead.iter().zip(&words).all(|(l, w)| bare(w) == *l) {
                words.drain(..lead.len());
                continue 'strip;
            }
        }
        break;
    }
    words.truncate(AUTO_TITLE_MAX_WORDS);
    // A cut name shouldn't end on "to" or "the".
    const TAILS: &[&str] = &[
        "a", "an", "the", "to", "for", "of", "in", "on", "with", "and", "or", "at", "by", "from",
        "my", "your", "our", "that", "this", "who", "which", "when", "where", "is", "are",
    ];
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| TAILS.contains(&bare(w).as_str()))
    {
        words.pop();
    }
    let mut t = String::new();
    for w in &words {
        if t.chars().count() + 1 + w.chars().count() > AUTO_TITLE_MAX_CHARS {
            break;
        }
        if !t.is_empty() {
            t.push(' ');
        }
        t.push_str(w);
    }
    let t = t.trim_end_matches(['.', ',', ':', ';', '-', '—']);
    let mut chars = t.chars();
    let first = chars.next()?;
    clean_title(&(first.to_uppercase().collect::<String>() + chars.as_str()))
}

/// The messages for the one small model call that names a conversation.
pub fn auto_title_prompt(first_message: &str, reply: &str) -> Vec<serde_json::Value> {
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    vec![
        serde_json::json!({
            "role": "system",
            "content": "You name chat conversations for a list, like a note's title. Reply with a title of 2 to 5 words for the conversation below, in the language it is written in. Name the subject, not the request: \"Three.js dog demo\", not \"Make a demo\". No quotes, no ending punctuation, no emoji, nothing else."
        }),
        serde_json::json!({
            "role": "user",
            "content": format!(
                "The person wrote:\n{}\n\nThe reply began:\n{}",
                cut(first_message, 1200),
                cut(reply, 800)
            )
        }),
    ]
}

/// Where the pictures of checked pages are kept (`<home>/previews/<id>.png`).
pub const PREVIEWS_DIR: &str = "previews";

/// The page pictures a deleted conversation's cards showed: the `preview` events in its
/// trace, kept only for well-formed ids whose picture is a plain file.
pub fn preview_pictures(paths: &Paths, trace: &[serde_json::Value]) -> Vec<PathBuf> {
    let dir = paths.home.join(PREVIEWS_DIR);
    let mut out: Vec<PathBuf> = trace
        .iter()
        .filter(|e| e["type"] == "preview")
        .filter_map(|e| e["preview"].as_str())
        .filter(|id| {
            id.strip_prefix("pv_").is_some_and(|b| {
                (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
            })
        })
        .map(|id| dir.join(format!("{id}.png")))
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    out.dedup();
    out
}

/// Plan files a deleted conversation's runs used, as home-relative paths, kept only when
/// they are plain files directly in the plans folder.
pub fn own_plan_files(paths: &Paths, rels: &[String]) -> Vec<PathBuf> {
    let plans = paths.plans();
    let mut out = Vec::new();
    for rel in rels {
        let p = paths.home.join(rel);
        let inside = p.parent() == Some(plans.as_path())
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".md") && !n.starts_with('.'));
        if inside && !out.contains(&p) && is_plain_file(&p) {
            out.push(p);
        }
    }
    out
}

fn is_plain_file(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_well_formed_pictures_are_picked() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let dir = home.path().join(PREVIEWS_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pv_AAAA1.png"), b"x").unwrap();
        let trace = vec![
            serde_json::json!({"type": "preview", "preview": "pv_AAAA1"}),
            serde_json::json!({"type": "preview", "preview": "pv_NOPIC1"}),
            serde_json::json!({"type": "preview", "preview": "../escape"}),
            serde_json::json!({"type": "tool.result", "preview": "pv_AAAA1"}),
        ];
        assert_eq!(
            preview_pictures(&paths, &trace),
            vec![dir.join("pv_AAAA1.png")]
        );
    }

    #[test]
    fn arrange_puts_new_conversations_on_top_and_keeps_the_saved_order() {
        let existing: Vec<String> = ["conv_D", "conv_C", "conv_B", "conv_A"]
            .map(String::from)
            .to_vec();
        let saved: Vec<String> = ["conv_A", "conv_gone", "conv_C", "conv_A", "conv_B"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            arrange(&existing, &saved),
            ["conv_D", "conv_A", "conv_C", "conv_B"]
        );
        assert_eq!(arrange(&existing, &[]), existing);
    }

    #[test]
    fn typed_names_become_one_short_line() {
        assert_eq!(
            clean_title("  Dog   demo\n\tv2 "),
            Some("Dog demo v2".into())
        );
        assert_eq!(clean_title(" \n "), None);
        assert_eq!(
            clean_title(&"x".repeat(200)).unwrap().chars().count(),
            TITLE_MAX
        );
    }

    #[test]
    fn suggested_names_are_cleaned_or_refused() {
        assert_eq!(
            clean_auto_title("\"Three.js dog demo.\""),
            Some("Three.js dog demo".into())
        );
        assert_eq!(
            clean_auto_title("<think>they want a dog</think>\n\nTitle: **Dog demo**"),
            Some("Dog demo".into())
        );
        assert_eq!(clean_auto_title("<think>never closed"), None);
        assert_eq!(clean_auto_title(""), None);
        assert_eq!(
            clean_auto_title(
                "Sure! Here is a title you could use for this conversation about dogs"
            ),
            None
        );
        assert_eq!(
            clean_auto_title("Dog demo\nSecond line"),
            Some("Dog demo".into())
        );
    }

    #[test]
    fn a_local_title_is_the_first_sentence_without_its_lead_in() {
        let t = |s: &str| local_auto_title(s);
        assert_eq!(
            t("Hey Kip, can you plan a weekend trip to Big Sur for two? We like hiking."),
            Some("Plan a weekend trip to Big Sur".into())
        );
        assert_eq!(
            t("please fix the login page."),
            Some("Fix the login page".into())
        );
        assert_eq!(t("Three.js dog demo"), Some("Three.js dog demo".into()));
        assert_eq!(
            t("Write a long story about a fox who lives in the woods"),
            Some("Write a long story about a fox".into())
        );
        assert_eq!(
            t("\n\nI want you to write a haiku about rain\nand more"),
            Some("Write a haiku about rain".into())
        );
        assert_eq!(t("Kip"), Some("Kip".into()));
        assert_eq!(t("   "), None);
        assert_eq!(t("?"), None);
        let long = "a".repeat(200);
        assert_eq!(t(&long), None);
    }

    #[test]
    fn meta_round_trips_and_an_empty_one_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let conv = "conv_01ABCDEF";
        let meta = Meta {
            title: Some("Dog demo".into()),
            auto_title: None,
            symbol: None,
            workspace: None,
            coding_folder: None,
        };
        assert!(
            write_meta(&paths, conv, &meta).is_err(),
            "no folder, no file"
        );
        fs::create_dir_all(paths.conv_dir(conv)).unwrap();
        write_meta(&paths, conv, &meta).unwrap();
        assert_eq!(read_meta(&paths, conv), meta);
        write_meta(&paths, conv, &Meta::default()).unwrap();
        assert!(!paths.conv_dir(conv).join("meta.json").exists());
        assert_eq!(read_meta(&paths, conv), Meta::default());
    }

    #[test]
    fn workspace_round_trips_and_old_meta_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let conv = "conv_01WSMETA";
        fs::create_dir_all(paths.conv_dir(conv)).unwrap();
        // A conversation from before workspaces: no `workspace` at all.
        fs::write(
            paths.conv_dir(conv).join("meta.json"),
            r#"{"title": "Old one"}"#,
        )
        .unwrap();
        assert_eq!(read_meta(&paths, conv).workspace, None);

        for ws in [
            WorkspaceMeta::Isolated,
            WorkspaceMeta::Project {
                path: "/Users/me/site".into(),
            },
        ] {
            let meta = Meta {
                workspace: Some(ws.clone()),
                ..Default::default()
            };
            write_meta(&paths, conv, &meta).unwrap();
            assert_eq!(read_meta(&paths, conv), meta);
            assert!(!meta.is_empty(), "a workspace alone keeps the file");
        }
        let raw = fs::read_to_string(paths.conv_dir(conv).join("meta.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            v["workspace"],
            serde_json::json!({"kind": "project", "path": "/Users/me/site"})
        );
        let isolated: Meta = serde_json::from_str(r#"{"workspace":{"kind":"isolated"}}"#).unwrap();
        assert_eq!(isolated.workspace, Some(WorkspaceMeta::Isolated));
    }

    #[test]
    fn only_plan_files_in_the_plans_folder_are_a_conversations_own() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        fs::create_dir_all(paths.plans()).unwrap();
        fs::write(paths.plans().join("2026-12-17-dog.md"), "x").unwrap();
        fs::write(dir.path().join("config.yaml"), "x").unwrap();
        let rels: Vec<String> = [
            "plans/2026-12-17-dog.md",
            "plans/2026-12-17-dog.md",
            "plans/../config.yaml",
            "config.yaml",
            "plans/missing.md",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            own_plan_files(&paths, &rels),
            vec![paths.plans().join("2026-12-17-dog.md")]
        );
    }
}
