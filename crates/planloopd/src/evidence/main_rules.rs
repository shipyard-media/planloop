//! Main's step classifier (planloop main at 84203a5), ported as it was.
//!
//! The branch never decides a step is *less* of a write than main does. Everything here is main's
//! code, unchanged apart from names and visibility: main's tokenizer, main's verb list, main's
//! noun markers and main's targets.

use super::{norm_loc, url_host, Target, TargetKind};

/// Main's word splitter: lower case, split on anything that is not a letter or a digit.
pub(super) fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) const WRITE_VERBS: &[&str] = &[
    "post",
    "put",
    "patch",
    "send",
    "submit",
    "create",
    "write",
    "save",
    "insert",
    "update",
    "delete",
    "remove",
    "pay",
    "cancel",
    "book",
    "append",
    "rename",
    "notify",
    "email",
    "upload",
    "publish",
    "charge",
    "refund",
    "transfer",
    "fix",
    "replace",
    "set",
    "change",
    "modify",
    "edit",
    "add",
    "bump",
    "place",
    "archive",
    "deploy",
    "approve",
    "reject",
    "close",
    "reopen",
    "invite",
    "share",
    "forward",
    "merge",
    "move",
    "assign",
    "schedule",
    "enable",
    "disable",
    "grant",
    "revoke",
    "release",
    "push",
    "commit",
    "rollback",
    "restart",
    "subscribe",
    "unsubscribe",
    "purchase",
    "buy",
    "drop",
    "truncate",
    "wipe",
    "restore",
    "reset",
    "kill",
    "purge",
    "erase",
    "destroy",
    "terminate",
    "uninstall",
    "revert",
    "flush",
    "overwrite",
    "clear",
    "rotate",
    "stop",
];

/// Words after which main does not count a verb ("the update", "a release").
pub(super) const NOUNISH: &[&str] = &[
    "the", "a", "an", "latest", "new", "this", "that", "last", "any", "no", "your", "my",
];

/// The words of the step that main counts as a write verb, as indices into the word list.
pub(super) fn hits(ws: &[String]) -> Vec<usize> {
    ws.iter()
        .enumerate()
        .filter(|(i, w)| {
            WRITE_VERBS.contains(&w.as_str())
                && !(*i > 0 && NOUNISH.contains(&ws[i - 1].as_str()))
                && !(*w == "add"
                    && matches!(ws.get(i + 1).map(String::as_str), Some("up" | "together")))
        })
        .map(|(i, _)| i)
        .collect()
}

/// Does the step ask for a change? Main's rule, word for word.
pub(super) fn is_write_step(step: &str) -> bool {
    !hits(&words(step)).is_empty()
}

const FILE_EXTS: &[&str] = &[
    "md", "csv", "json", "db", "txt", "yaml", "yml", "log", "sql", "html", "toml", "xml", "tsv",
    "pdf", "ini", "cfg",
];

/// Paths, URL paths, files, recipients and tables a step names exactly (no placeholders).
pub fn step_targets(step: &str) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    fn push(t: Target, out: &mut Vec<Target>) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    for raw in step.split_whitespace() {
        let w = raw.trim_matches(|c: char| ",.;:()\"'\x60[]".contains(c));
        if w.len() < 3 || w.contains('<') || w.contains('{') || w.contains('}') {
            continue;
        }
        let w = w.trim_end_matches(|c: char| ",.;:".contains(c));
        if w.contains('@') && w.contains('.') && !w.starts_with('@') && !w.contains('/') {
            push(
                Target {
                    kind: TargetKind::Person,
                    value: w.to_lowercase(),
                    host: None,
                },
                &mut out,
            );
            continue;
        }
        let loc = norm_loc(w);
        if loc.len() < 3 {
            continue;
        }
        let file = loc.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && FILE_EXTS.contains(&ext.to_lowercase().as_str())
        });
        const NOT_PATHS: &[&str] = &["and/or", "read/write", "n/a", "w/o", "i/o", "either/or"];
        let slash = loc.contains('/') && !NOT_PATHS.contains(&loc.as_str());
        let kind = if file {
            TargetKind::File
        } else if slash && loc.starts_with('/') {
            TargetKind::Url
        } else if slash {
            TargetKind::Path
        } else {
            continue;
        };
        push(
            Target {
                kind,
                value: loc,
                host: url_host(w),
            },
            &mut out,
        );
    }
    // Tables: "into orders", "update orders", "delete from orders", "the orders table".
    let ws = words(step);
    const SKIP: &[&str] = &[
        "the", "a", "an", "all", "each", "every", "rows", "row", "table", "database", "db", "it",
        "this", "that", "them", "its", "their", "new", "our", "my", "your", "plan", "reply",
        "answer", "step", "count", "total", "status",
    ];
    for (i, w) in ws.iter().enumerate() {
        let next = || {
            ws[i + 1..]
                .iter()
                .find(|n| !matches!(n.as_str(), "the" | "a" | "an" | "table"))
        };
        let hit = match w.as_str() {
            // "update a git branch": a table is a named thing, never "a" or "an" something.
            "update" if matches!(ws.get(i + 1).map(String::as_str), Some("a" | "an")) => None,
            "into" | "update" => next().cloned(),
            "from" if i > 0 && ws[i - 1] == "delete" => next().cloned(),
            "table" if i > 0 => Some(ws[i - 1].clone()),
            _ => None,
        };
        if let Some(t) = hit {
            if !SKIP.contains(&t.as_str()) && t.len() >= 3 {
                push(
                    Target {
                        kind: TargetKind::Table,
                        value: t,
                        host: None,
                    },
                    &mut out,
                );
            }
        }
    }
    out
}
