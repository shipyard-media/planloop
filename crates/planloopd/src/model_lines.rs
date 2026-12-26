//! Which of a service's models to show first, read from their ids (#173).
//!
//! A service may offer hundreds. What people look for is the newest of each
//! maker's main lines, such as the newest Claude Opus, and that can't come from
//! a list of names kept here: it would be out of date with the next release. An
//! id says enough by itself. `anthropic/claude-opus-5.6` is version 5.6 of its
//! maker's `claude opus` line, so it takes the place of 5.5, and a line nobody
//! has heard of yet is a line like any other.
//!
//! Ids are taken newest first, the order [`crate::model::newest_first`] puts
//! them in where the service dates its models.

/// The most models a long catalog is cut to when nobody is searching.
const SHOWN: usize = 20;

/// A long catalog shows at least this many, if it has them.
const AT_LEAST: usize = 8;

/// A catalog this short is shown whole.
const SHORT: usize = 25;

/// How many lines of a maker's a service with many makers shows. These are the
/// makers the agent may use out of the box (`access`). Others are a search away.
const MAKERS: &[(&str, usize)] = &[
    ("anthropic", 5),
    ("openai", 5),
    ("google", 3),
    ("x-ai", 2),
    ("deepseek", 1),
    ("qwen", 1),
    ("moonshotai", 1),
    ("mistralai", 1),
    ("meta-llama", 1),
];

/// Words that say how finished a model is, not which line it belongs to.
const NOT_A_LINE: &[&str] = &[
    "latest",
    "preview",
    "beta",
    "exp",
    "experimental",
    "instruct",
    "it",
    "chat",
];

/// Major and minor version. `4.20` is written for 4.2, while `5.10` follows 5.9.
type Version = (u32, u32);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Parsed {
    maker: String,
    /// The name without its version: `claude opus`, `gpt astra`, `llama 70b`.
    line: Vec<String>,
    version: Option<Version>,
    /// It names a dated snapshot or an alias (`~maker/…-latest`), so the plain
    /// id is the one to show.
    pinned: bool,
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn minor(s: &str) -> Option<u32> {
    let n: u32 = s.parse().ok()?;
    Some(if s.len() == 2 && n >= 20 && n.is_multiple_of(10) {
        n / 10
    } else {
        n
    })
}

/// `5` or `5.6` as a version, not `70b` or `20251101`.
fn version(s: &str) -> Option<(u32, Option<u32>)> {
    let (major, rest) = s
        .split_once('.')
        .map_or((s, None), |(major, rest)| (major, Some(rest)));
    if !digits(major) || major.len() > 2 {
        return None;
    }
    let minor = match rest {
        Some(rest) => {
            let first = rest.split('.').next().unwrap_or(rest);
            if !digits(first) || first.len() > 2 {
                return None;
            }
            Some(minor(first)?)
        }
        None => None,
    };
    Some((major.parse().ok()?, minor))
}

/// Splits `qwen3.5` into `qwen` and `3.5`, and `4o` into `4` and `o`. A size
/// such as `70b` or `a3b` stays whole.
fn split_word(part: &str) -> Vec<&str> {
    let letters = part.bytes().take_while(u8::is_ascii_alphabetic).count();
    if letters > 0 && letters < part.len() {
        let (word, rest) = part.split_at(letters);
        if version(rest).is_some() {
            return vec![word, rest];
        }
    }
    if let Some(number) = part.strip_suffix('o').filter(|n| version(n).is_some()) {
        return vec![number, "o"];
    }
    vec![part]
}

fn parse(id: &str) -> Parsed {
    let id = id.trim().to_ascii_lowercase();
    let (maker, name) = id.rsplit_once('/').unwrap_or(("", &id));
    let name = name.split(':').next().unwrap_or(name);
    let mut p = Parsed {
        maker: maker.trim_start_matches('~').to_string(),
        line: Vec::new(),
        version: None,
        pinned: maker.starts_with('~'),
    };
    // Whether the word before was the major version, so `opus-5-6` is 5.6.
    let mut open = false;
    for part in name
        .split(['-', '_', '@', ' '])
        .filter(|part| !part.is_empty())
        .flat_map(split_word)
    {
        if digits(part) && part.len() >= 3 {
            p.pinned = true;
            open = false;
            continue;
        }
        match version(part) {
            Some((major, minor)) if p.version.is_none() => {
                p.version = Some((major, minor.unwrap_or(0)));
                open = minor.is_none();
            }
            Some((n, None)) if open => {
                p.version = p.version.map(|(major, _)| (major, n));
                open = false;
            }
            Some(_) => open = false,
            None => {
                open = false;
                if part == "latest" {
                    p.pinned = true;
                }
                // `v` only introduces the version: `deepseek-v4.1`.
                if part != "v" && !NOT_A_LINE.contains(&part) {
                    p.line.push(part.to_string());
                }
            }
        }
    }
    p
}

/// Whether every word of `a` is in `b`, which has more.
fn within(a: &[String], b: &[String]) -> bool {
    a.len() < b.len() && a.iter().all(|w| b.contains(w))
}

/// Whether `b` takes `a`'s place: the same model newer or under a plainer id, a
/// newer one that `a` is only a special kind of (`grok-4.7` over `grok-4.3-fast`),
/// or a later generation that went on under longer names (`gpt-6-astra` over
/// `gpt-5.2`).
fn replaces(b: &Parsed, a: &Parsed) -> bool {
    if a.maker != b.maker || a.line.first() != b.line.first() {
        return false;
    }
    if a.line == b.line {
        return (b.version, !b.pinned) > (a.version, !a.pinned);
    }
    let (Some(old), Some(new)) = (a.version, b.version) else {
        return false;
    };
    (within(&b.line, &a.line) && new > old) || (within(&a.line, &b.line) && new.0 > old.0)
}

/// For each of `ids`, whether a newer one among them takes its place.
pub fn older(ids: &[String]) -> Vec<bool> {
    older_of(&ids.iter().map(|id| parse(id)).collect::<Vec<_>>())
}

fn older_of(parsed: &[Parsed]) -> Vec<bool> {
    let mut makers: std::collections::HashMap<&str, Vec<usize>> = Default::default();
    for (i, p) in parsed.iter().enumerate() {
        makers.entry(&p.maker).or_default().push(i);
    }
    let mut out = vec![false; parsed.len()];
    for group in makers.values() {
        for &a in group {
            out[a] = group.iter().any(|&b| {
                replaces(&parsed[b], &parsed[a])
                    // Two ids that say the same: the first is enough.
                    || (b < a && parsed[b] == parsed[a])
            });
        }
    }
    out
}

/// What to show of `ids` when nobody is searching: all of a short catalog, and of
/// a long one the newest model of each maker's lines.
pub fn shown(ids: &[String]) -> Vec<String> {
    if ids.len() <= SHORT {
        return ids.to_vec();
    }
    let parsed: Vec<Parsed> = ids.iter().map(|id| parse(id)).collect();
    let older = older_of(&parsed);
    let current: Vec<usize> = (0..ids.len()).filter(|&i| !older[i]).collect();
    // A special kind of a model that is there too, such as `grok-4.7-fast`.
    let special = |i: usize| {
        current.iter().any(|&b| {
            parsed[b].maker == parsed[i].maker
                && parsed[b].version >= parsed[i].version
                && within(&parsed[b].line, &parsed[i].line)
        })
    };
    // How many generations its family has moved on since: `gpt-3.5-turbo` was
    // never replaced under that name, but nobody looks for it.
    let behind = |i: usize| {
        let since = parsed[..i]
            .iter()
            .filter(|p| p.maker == parsed[i].maker && p.line.first() == parsed[i].line.first())
            .filter_map(|p| p.version.map(|v| v.0))
            .max()
            .unwrap_or(0);
        parsed[i].version.map_or(0, |v| since.saturating_sub(v.0))
    };
    let mut lines: Vec<(u32, usize)> = current
        .iter()
        .filter(|&&i| !special(i))
        .map(|&i| (behind(i), i))
        .filter(|(behind, _)| *behind <= 1)
        .collect();
    lines.sort();
    let mut out: Vec<usize> = Vec::new();
    if parsed
        .iter()
        .any(|p| MAKERS.iter().any(|(m, _)| *m == p.maker))
    {
        for (maker, most) in MAKERS {
            let theirs = lines.iter().filter(|(_, i)| parsed[*i].maker == *maker);
            out.extend(theirs.take(*most).map(|(_, i)| *i));
        }
    } else {
        out.extend(lines.iter().map(|(_, i)| *i));
    }
    out.truncate(SHOWN);
    for i in current.into_iter().chain(0..ids.len()) {
        if out.len() >= AT_LEAST {
            break;
        }
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out.into_iter().map(|i| ids[i].clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    fn read(id: &str) -> (String, Option<Version>, bool) {
        let p = parse(id);
        (p.line.join(" "), p.version, p.pinned)
    }

    #[test]
    fn an_id_says_its_line_and_version() {
        for (id, line, version, pinned) in [
            (
                "anthropic/claude-opus-5.6",
                "claude opus",
                Some((5, 6)),
                false,
            ),
            ("claude-opus-5-6", "claude opus", Some((5, 6)), false),
            ("claude-opus-5", "claude opus", Some((5, 0)), false),
            (
                "claude-opus-4-5-20251101",
                "claude opus",
                Some((4, 5)),
                true,
            ),
            (
                "anthropic/claude-3.7-sonnet:thinking",
                "claude sonnet",
                Some((3, 7)),
                false,
            ),
            ("openai/gpt-6.3-astra", "gpt astra", Some((6, 3)), false),
            ("gpt-4o-2024-08-06", "gpt o", Some((4, 0)), true),
            ("o4-mini", "o mini", Some((4, 0)), false),
            ("openai/gpt-oss-120b", "gpt oss 120b", None, false),
            (
                "x-ai/grok-4.7-build-fast",
                "grok build fast",
                Some((4, 7)),
                false,
            ),
            (
                "grok-4.20-0309-reasoning",
                "grok reasoning",
                Some((4, 2)),
                true,
            ),
            ("~google/gemini-helium-latest", "gemini helium", None, true),
            (
                "google/gemini-3.1-pro-preview",
                "gemini pro",
                Some((3, 1)),
                false,
            ),
            (
                "deepseek/deepseek-v4.1-flash-1214",
                "deepseek flash",
                Some((4, 1)),
                true,
            ),
            ("qwen/qwen3.8-27b", "qwen 27b", Some((3, 8)), false),
            ("qwen/qwen4-35b-a3b", "qwen 35b a3b", Some((4, 0)), false),
            (
                "llama-3.3-70b-versatile",
                "llama 70b versatile",
                Some((3, 3)),
                false,
            ),
            ("moonshotai/kimi-k3", "kimi k", Some((3, 0)), false),
        ] {
            assert_eq!(read(id), (line.to_string(), version, pinned), "{id}");
        }
        assert!(parse("m-5.10").version > parse("m-5.9").version);
        assert!(parse("m-4.3").version > parse("m-4.20").version);
    }

    #[test]
    fn a_newer_model_takes_the_place_of_the_one_before() {
        let list = ids(&[
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5-5-20260922",
            "claude-haiku-4-5",
            "gpt-6-astra",
            "gpt-5.2",
            "gpt-5.2-pro",
            "gpt-5-mini",
            "grok-4.7",
            "grok-4.3-fast",
            "gemini-helium",
        ]);
        let old: Vec<&str> = list
            .iter()
            .zip(older(&list))
            .filter(|(_, older)| *older)
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(
            old,
            [
                "claude-opus-5-5",
                "claude-opus-5-5-20260922",
                "gpt-5.2",
                "gpt-5-mini",
                "grok-4.3-fast"
            ]
        );
    }

    /// The start of OpenRouter's list on Dec 24 2026, then filler and older ones.
    fn openrouter(first: &[&str]) -> Vec<String> {
        let mut list = ids(first);
        list.extend(ids(&[
            "tencent/hy4.1-flash",
            "openai/gpt-6.2-cyber",
            "anthropic/claude-sonnet-5.6",
            "subquadratic/subq-savant-1.5",
            "~google/gemini-helium-latest",
            "google/gemini-helium",
            "mistralai/mistral-5-flash",
            "mistralai/mistral-5-nano",
            "deepseek/deepseek-v4.1-flash-1214",
            "openai/gpt-6.3-astra",
            "qwen/qwen4-35b-a3b",
            "z-ai/glm-5.4",
            "google/gemini-4-neon",
            "x-ai/grok-4.7",
            "x-ai/grok-4.7-build-fast",
            "openai/gpt-6.2-sol",
            "openai/gpt-6.2-astra",
            "openai/gpt-6.1-terra",
            "openai/gpt-6-luna",
            "anthropic/claude-fable-5.2",
            "anthropic/claude-opus-5.5",
            "anthropic/claude-haiku-5.5",
        ]));
        list.extend((0..300).map(|i| format!("maker{}/thing-{i}b", i % 60)));
        list.extend(ids(&[
            "anthropic/claude-opus-4.1",
            "openai/gpt-3.5-turbo",
            "moonshotai/kimi-k3",
            "meta-llama/llama-4-maverick",
        ]));
        list
    }

    #[test]
    fn the_newest_of_each_main_line_is_shown_wherever_it_stands() {
        for opus_first in [true, false] {
            let mut list = openrouter(if opus_first {
                &["anthropic/claude-opus-5.6"]
            } else {
                &[]
            });
            if !opus_first {
                list.push("anthropic/claude-opus-5.6".into());
            }
            let shown = shown(&list);
            assert!(shown.len() <= SHOWN, "{shown:?}");
            for id in [
                "anthropic/claude-opus-5.6",
                "anthropic/claude-sonnet-5.6",
                "anthropic/claude-haiku-5.5",
                "anthropic/claude-fable-5.2",
                "openai/gpt-6.3-astra",
                "openai/gpt-6.2-sol",
                "openai/gpt-6-luna",
                "google/gemini-helium",
                "google/gemini-4-neon",
                "x-ai/grok-4.7",
                "deepseek/deepseek-v4.1-flash-1214",
                "moonshotai/kimi-k3",
            ] {
                assert!(shown.iter().any(|s| s == id), "{id} not in {shown:?}");
            }
            for id in [
                "anthropic/claude-opus-5.5",
                "openai/gpt-6.2-astra",
                "openai/gpt-3.5-turbo",
                "x-ai/grok-4.7-build-fast",
                "~google/gemini-helium-latest",
                "maker1/thing-1b",
            ] {
                assert!(!shown.iter().any(|s| s == id), "{id} in {shown:?}");
            }
        }
    }

    #[test]
    fn a_line_nobody_has_heard_of_is_shown_like_any_other() {
        // A new line of a maker people know, and a new generation of an old one.
        let list = openrouter(&["anthropic/claude-lyric-1", "anthropic/claude-opus-7"]);
        let shown = shown(&list);
        assert!(shown.contains(&"anthropic/claude-lyric-1".to_string()));
        assert!(shown.contains(&"anthropic/claude-opus-7".to_string()));

        // A service that lists only makers and families nobody knows.
        let list: Vec<String> = (0..40).map(|i| format!("zorb{i}/quux-{i}.1")).collect();
        let few = super::shown(&list);
        assert!((AT_LEAST..=SHOWN).contains(&few.len()), "{few:?}");
        // And one whose ids say nothing at all.
        let list: Vec<String> = (0..40).map(|i| format!("misc-model-{i}")).collect();
        assert_eq!(super::shown(&list).len(), AT_LEAST);
    }

    #[test]
    fn a_short_catalog_is_shown_whole() {
        let list = ids(&["claude-opus-5-6", "claude-opus-5-5", "claude-opus-4-1"]);
        assert_eq!(shown(&list), list);
        assert!(shown(&[]).is_empty());
    }
}
