//! Ticks on the lists in a reply (kip#161). A model writes a list to work through as Markdown
//! task items (`- [ ] Headlamp`); the person ticks them off in an app. The reply itself is never
//! rewritten: what they ticked is kept beside the trace in `ticks.json`, by run and item, and laid
//! over the text when it goes to a model, so "what's left?" has the right answer.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::paths::Paths;
use crate::util::atomic_write;

/// Item number (from 0, over the whole of a run's replies) to whether it's ticked now. Only
/// what the person changed.
pub type RunTicks = BTreeMap<usize, bool>;
pub type Ticks = BTreeMap<String, RunTicks>;

fn path(paths: &Paths, conv: &str) -> PathBuf {
    paths.conv_dir(conv).join("ticks.json")
}

pub fn read(paths: &Paths, conv: &str) -> Ticks {
    std::fs::read(path(paths, conv))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn write(paths: &Paths, conv: &str, ticks: &Ticks) -> std::io::Result<()> {
    atomic_write(&path(paths, conv), &serde_json::to_vec_pretty(ticks)?)
}

/// What the apps get: `[{run, item, done}]`.
pub fn view(ticks: &Ticks) -> Vec<Value> {
    ticks
        .iter()
        .flat_map(|(run, items)| {
            items
                .iter()
                .map(move |(item, done)| json!({"run": run, "item": item, "done": done}))
        })
        .collect()
}

/// Where the mark is in a line that is a task item: the byte between the brackets.
fn mark(line: &str) -> Option<usize> {
    let bare = line.trim_start();
    let indent = line.len() - bare.len();
    let bullet = if bare.starts_with(['-', '*', '+']) {
        1
    } else {
        let digits = bare.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits > 9 || !bare[digits..].starts_with(['.', ')']) {
            return None;
        }
        digits + 1
    };
    let rest = &bare[bullet..];
    // As Kip reads it (KipKit's Markdown), so both count the same items.
    if !rest.starts_with(' ') {
        return None;
    }
    let gap = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let b = &rest.as_bytes()[gap..];
    let ok = b.len() > 4
        && b[0] == b'['
        && matches!(b[1], b' ' | b'x' | b'X')
        && b[2] == b']'
        && b[3] == b' '
        && !rest[gap + 4..].trim().is_empty();
    ok.then_some(indent + bullet + gap + 1)
}

/// The character and length of the fence a code block opens with.
fn fence(bare: &str) -> Option<(char, usize)> {
    let c = bare.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let n = bare.chars().take_while(|b| *b == c).count();
    // "```code```" on one line is no block.
    (n >= 3 && !(c == '`' && bare[n..].contains('`'))).then_some((c, n))
}

/// Goes through the task items of a text in order, leaving out code blocks. `f` gets each
/// item's number and says what its mark should be.
fn each(text: &str, first: usize, mut f: impl FnMut(usize) -> Option<bool>) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut n = first;
    let mut code: Option<(char, usize)> = None;
    for line in text.split_inclusive('\n') {
        let bare = line.trim();
        match (code, fence(bare)) {
            (Some((c, n)), _) => {
                if bare.len() >= n && bare.chars().all(|b| b == c) {
                    code = None;
                }
            }
            (None, Some(f)) => code = Some(f),
            (None, None) => {
                if let Some(at) = mark(line) {
                    if let Some(done) = f(n) {
                        out.push_str(&line[..at]);
                        out.push(if done { 'x' } else { ' ' });
                        out.push_str(&line[at + 1..]);
                        n += 1;
                        continue;
                    }
                    n += 1;
                }
            }
        }
        out.push_str(line);
    }
    (out, n - first)
}

/// How many task items a text has.
pub fn count(text: &str) -> usize {
    each(text, 0, |_| None).1
}

/// Lays what the person ticked over a conversation's replies, message by message in order.
pub struct Overlay {
    ticks: Ticks,
    /// Items seen so far in each run.
    seen: BTreeMap<String, usize>,
}

impl Overlay {
    pub fn new(paths: &Paths, conv: &str) -> Self {
        Self {
            ticks: read(paths, conv),
            seen: BTreeMap::new(),
        }
    }

    /// The text of the run's next reply as the person sees it now.
    pub fn text(&mut self, run: &str, text: &str) -> String {
        let Some(items) = self.ticks.get(run) else {
            return text.to_string();
        };
        let first = self.seen.entry(run.to_string()).or_default();
        let (out, n) = each(text, *first, |i| items.get(&i).copied());
        *first += n;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "Here's your list:\n\n- [ ] Warm layers\n- [x] Rain shell\n  1. [ ] Headlamp\n\n```\n- [ ] not this\n```\n- plain\n- [ ]\n- [link](x) no\n* [X] Water filter";

    #[test]
    fn only_real_items_count() {
        assert_eq!(count(LIST), 4);
        assert_eq!(count("no list here"), 0);
        assert_eq!(count("- [ ] é\n- [x] ü"), 2);
        assert_eq!(
            count("```one line```\n- [ ] a\n~~~\n```\n- [ ] b\n~~~~\n-  [ ] c"),
            2
        );
    }

    #[test]
    fn ticks_are_laid_over_the_text_and_nothing_else_changes() {
        let mut o = Overlay {
            ticks: BTreeMap::from([(
                "run_a".to_string(),
                BTreeMap::from([(0, true), (1, false), (5, true)]),
            )]),
            seen: BTreeMap::new(),
        };
        let out = o.text("run_a", LIST);
        assert!(out.contains("- [x] Warm layers\n- [ ] Rain shell\n  1. [ ] Headlamp"));
        assert!(out.contains("- [ ] not this"));
        assert_eq!(out.len(), LIST.len());
        // The run's next reply carries on counting.
        assert_eq!(
            o.text("run_a", "- [ ] Tent\n- [ ] Stove"),
            "- [ ] Tent\n- [x] Stove"
        );
        assert_eq!(o.text("run_b", "- [ ] Tent"), "- [ ] Tent");
    }
}
