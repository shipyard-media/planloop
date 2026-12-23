//! Skills: how to do one kind of task well, read only when a request needs it.
//!
//! Kip comes with a small starter set, one `SKILL.md` each under `skills/`, built into
//! planloopd. They belong to everyone who uses this Mac. The skills a person saves live in
//! their own memory store (`skills.write` on the Musterbook server) and belong to them. When
//! the two have the same name the person's version is used, so an update to a built-in skill
//! never touches one they changed: removing their version brings Kip's back.
//!
//! The model sees one line for each skill that's on ([`Shelf::prompt`]) and reads the rest with
//! `skill.open`. A skill can come with a ready-made page: `skill.page` checks the data the
//! model read and code puts it in the page, so the model never writes the page (kip#167).
//!
//! Which skills are off is kept in `settings.json` as `skills_off`.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use planloop_contract::parse_front_matter;
use serde_json::{json, Value};

use crate::attachments::Meta;
use crate::engine::{ApiError, Engine};
use crate::mcp;
use crate::paths::Paths;
use crate::tools::{function_name, Toolbox};
use crate::util::one_line;

pub const SKILL_OPEN: &str = "skill.open";
pub const SKILL_PAGE: &str = "skill.page";
const OFF_KEY: &str = "skills_off";

/// The skill that comes with a page.
pub const SPLIT: &str = "split-the-check";

/// The most room the list of skills takes in a prompt, in bytes. A subscription's CLI takes a
/// prompt of 8 KB in all.
pub const MAX_PROMPT_BYTES: usize = 1400;
/// The most of one skill's text the model reads.
const MAX_TEXT_BYTES: usize = 24 * 1024;

const SOURCES: &[&str] = &[
    include_str!("../skills/split-the-check/SKILL.md"),
    include_str!("../skills/plan-dinners/SKILL.md"),
    include_str!("../skills/plan-my-week/SKILL.md"),
    include_str!("../skills/read-this-for-me/SKILL.md"),
    include_str!("../skills/write-a-reply/SKILL.md"),
    include_str!("../skills/compare-before-buying/SKILL.md"),
];

/// A skill that comes with Kip.
#[derive(Debug, Clone)]
pub struct BuiltIn {
    pub name: String,
    /// Its name for people.
    pub title: String,
    /// When to use it, for the model.
    pub description: String,
    /// What it does, for people.
    pub summary: String,
    pub text: String,
}

/// The starter set, in the order people see it.
pub fn built_in() -> &'static [BuiltIn] {
    static SET: OnceLock<Vec<BuiltIn>> = OnceLock::new();
    SET.get_or_init(|| {
        SOURCES
            .iter()
            .map(|src| {
                let (front, text) = parse_front_matter(src).expect("a built-in skill parses");
                let s = |k: &str| front[k].as_str().unwrap_or_default().to_string();
                BuiltIn {
                    name: s("name"),
                    title: s("title"),
                    description: s("description"),
                    summary: s("summary"),
                    text: text.trim().to_string(),
                }
            })
            .collect()
    })
}

fn built_in_named(name: &str) -> Option<&'static BuiltIn> {
    built_in().iter().find(|b| b.name == name)
}

/// Where a skill comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    /// Saved by the person.
    Yours,
    /// The person's version of a built-in skill.
    Changed,
}

impl Source {
    fn code(self) -> &'static str {
        match self {
            Source::BuiltIn => "built_in",
            Source::Yours => "yours",
            Source::Changed => "changed",
        }
    }
}

/// One skill a person has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub title: String,
    pub description: String,
    pub summary: String,
    pub source: Source,
    pub on: bool,
}

impl Skill {
    fn json(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "summary": self.summary,
            "source": self.source.code(),
            "on": self.on,
        })
    }
}

/// Every skill a person has: the built-in ones first, then their own by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shelf {
    pub skills: Vec<Skill>,
}

/// "split-check" as people read it: "Split check".
fn title_of(name: &str) -> String {
    let words = name.replace(['-', '_'], " ");
    let mut c = words.trim().chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// A skill's name for people, for the line that says what Kip is doing.
pub(crate) fn title(name: &str) -> String {
    let plain = plain_name(name);
    built_in_named(&plain).map_or_else(|| title_of(&plain), |b| b.title.clone())
}

/// A name as the store and the built-in set write it, so "Split the Check" finds its skill.
fn plain_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .replace([' ', '_'], "-")
        .replace("--", "-")
}

/// The names that are switched off.
pub fn off(paths: &Paths) -> BTreeSet<String> {
    crate::settings::read_value(paths, OFF_KEY)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect()
}

fn set_off(paths: &Paths, name: &str, is_off: bool) -> Result<(), String> {
    let mut names = off(paths);
    let changed = if is_off {
        names.insert(name.to_string())
    } else {
        names.remove(name)
    };
    if !changed {
        return Ok(());
    }
    let value = (!names.is_empty()).then(|| json!(names));
    crate::settings::write_value(paths, OFF_KEY, value)
}

/// Whether the built-in skill `name` may be used.
pub fn is_on(paths: &Paths, name: &str) -> bool {
    !off(paths).contains(name)
}

impl Shelf {
    /// The built-in skills and the person's own (`skills.list`'s answer), with what's off.
    pub fn new(theirs: &Value, off: &BTreeSet<String>) -> Self {
        let theirs: Vec<(String, String)> = theirs["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["parse_error"].is_null())
            .filter_map(|s| {
                // The folder is the name every tool takes; the front matter may say another.
                let folder = s["path"]
                    .as_str()
                    .and_then(|p| p.strip_prefix("skills/")?.strip_suffix("/SKILL.md"));
                let name = folder.or_else(|| s["name"].as_str())?.to_string();
                let about = one_line(s["description"].as_str().unwrap_or("").trim(), 300);
                Some((name, about))
            })
            // How to use the store itself, which Kip's own instructions already say.
            .filter(|(name, _)| !name.is_empty() && name != "musterbook")
            .collect();
        let mut skills: Vec<Skill> = built_in()
            .iter()
            .map(|b| {
                let changed = theirs.iter().find(|(n, _)| *n == b.name);
                Skill {
                    name: b.name.clone(),
                    title: b.title.clone(),
                    description: changed
                        .map(|(_, d)| d.clone())
                        .filter(|d| !d.is_empty())
                        .unwrap_or_else(|| b.description.clone()),
                    summary: b.summary.clone(),
                    source: if changed.is_some() {
                        Source::Changed
                    } else {
                        Source::BuiltIn
                    },
                    on: !off.contains(&b.name),
                }
            })
            .collect();
        skills.extend(
            theirs
                .into_iter()
                .filter(|(n, _)| built_in_named(n).is_none())
                .map(|(name, about)| Skill {
                    title: title_of(&name),
                    summary: about.clone(),
                    description: about,
                    source: Source::Yours,
                    on: !off.contains(&name),
                    name,
                }),
        );
        Shelf { skills }
    }

    pub fn find(&self, name: &str) -> Option<&Skill> {
        let plain = plain_name(name);
        self.skills
            .iter()
            .find(|s| s.name == name.trim())
            .or_else(|| self.skills.iter().find(|s| plain_name(&s.name) == plain))
    }

    fn any_on(&self) -> bool {
        self.skills.iter().any(|s| s.on)
    }

    /// The skills that are on, for the model: one line each, the person's own first when they
    /// don't all fit.
    pub fn prompt(&self, open: &str, page: Option<&str>, write: Option<&str>) -> String {
        let mut out = format!(
            "Your skills say how to do these well. When a request fits one, call {open} with its name before you do anything else, and follow it. Skip them when none fits, and never mention that you opened one."
        );
        if let Some(page) = page {
            out.push_str(&format!(
                " {page} makes the page a skill comes with, also when you can't write files yourself."
            ));
        }
        if let Some(write) = write {
            out.push_str(&format!(
                " To change a skill for the user, open it, then save the whole new text under the same name with {write}."
            ));
        }
        let mut lines: Vec<(bool, String)> = self
            .skills
            .iter()
            .filter(|s| s.on)
            .map(|s| {
                let about = one_line(&s.description, 170);
                (
                    s.source == Source::Yours,
                    format!("\n- {}: {about}", s.name),
                )
            })
            .collect();
        let used: usize = out.len() + lines.iter().map(|l| l.1.len()).sum::<usize>();
        if used > MAX_PROMPT_BYTES {
            // Too many to describe: the person's own keep their names, and a name says a lot.
            lines = self
                .skills
                .iter()
                .filter(|s| s.on)
                .map(|s| {
                    let mine = s.source == Source::Yours;
                    let about = one_line(&s.description, if mine { 60 } else { 90 });
                    (mine, format!("\n- {}: {about}", s.name))
                })
                .collect();
            lines.sort_by_key(|l| !l.0);
        }
        let mut left = 0;
        for (_, line) in lines {
            if out.len() + line.len() + 80 <= MAX_PROMPT_BYTES {
                out.push_str(&line);
            } else {
                left += 1;
            }
        }
        if left > 0 {
            out.push_str(&format!(
                "\nAnd {left} more: {open} without a name lists them all."
            ));
        }
        out
    }

    /// Every skill that's on, for `skill.open` without a name.
    fn listing(&self) -> String {
        let mut out = String::from("The skills that are on:");
        for s in self.skills.iter().filter(|s| s.on) {
            out.push_str(&format!("\n- {}: {}", s.name, s.description));
        }
        out
    }
}

fn open_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(SKILL_OPEN),
        "description": "Read one of your skills: how to do that kind of task. Call it first when a request fits a skill you were told about, then follow what it says.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The skill's name, as you were told it. Leave it out to list them all."}
            },
            "additionalProperties": false
        }
    }})
}

fn page_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(SKILL_PAGE),
        "description": "Make the ready-made page a skill comes with, from data you read, and show it to the user. Open the skill first: it says what the data looks like. The numbers are checked, and the answer says what doesn't add up.",
        "parameters": {
            "type": "object",
            "properties": {
                "skill": {"type": "string", "description": "The skill's name."},
                "data": {"type": "object", "description": "What goes on the page, the way the skill says."}
            },
            "required": ["skill", "data"],
            "additionalProperties": false
        }
    }})
}

/// The offered tool of the person's memory store that ends in `suffix`, never one of an online
/// service: a third party doesn't get to give Kip instructions.
fn store_tool(tb: &Toolbox, suffix: &str) -> Option<(String, String)> {
    tb.function_ending(suffix)
        .filter(|(dotted, _)| !tb.is_remote_tool(dotted))
}

/// Asks the store behind `list` (`musterbook.skills.list`) for the person's own skills.
async fn theirs(tb: &mut Toolbox, list: &str) -> Value {
    let server = list.split('.').next().unwrap_or("");
    let Some(session) = tb.session(server) else {
        return Value::Null;
    };
    match session.call("skills.list", json!({})).await {
        Ok(r) if !r["isError"].as_bool().unwrap_or(false) => {
            mcp::result_json(&r).unwrap_or(Value::Null)
        }
        _ => Value::Null,
    }
}

/// Gives a run its skills: the list for its prompt and the tools to read and use them.
/// `skills.list` is taken away, since it knows nothing of the built-in ones and would tell the
/// model there are none.
pub async fn add_tools(tb: &mut Toolbox, cfg: &crate::config::Config, paths: &Paths) {
    use crate::config::Policy;
    if cfg.tools.policy(SKILL_OPEN) == Policy::Deny {
        return;
    }
    let list = store_tool(tb, "skills.list");
    let found = match &list {
        Some((dotted, _)) => theirs(tb, dotted).await,
        None => Value::Null,
    };
    let shelf = Shelf::new(&found, &off(paths));
    if let Some((dotted, _)) = &list {
        tb.remove_tool(dotted);
        for note in tb.instructions.values_mut() {
            *note = note
                .replace("check skills.list before", "look at your skills before")
                .replace(" Confirm with skills.list.", "");
        }
    }
    if !shelf.any_on() {
        tb.shelf = Some(shelf);
        return;
    }
    tb.add_builtin(SKILL_OPEN, open_spec(), true);
    if shelf.find(SPLIT).is_some_and(|s| s.on) && cfg.tools.policy(SKILL_PAGE) != Policy::Deny {
        tb.add_builtin(SKILL_PAGE, page_spec(), false);
    }
    tb.shelf = Some(shelf);
}

/// The list of skills for the prompt of a run, when it has any.
pub fn prompt(tb: &Toolbox) -> Option<String> {
    let open = tb.function_for(SKILL_OPEN)?;
    let page = tb.function_for(SKILL_PAGE);
    let write = store_tool(tb, "skills.write").map(|(_, f)| f);
    let shelf = tb.shelf.as_ref()?;
    Some(shelf.prompt(&open, page.as_deref(), write.as_deref()))
}

/// `skill.open`: a skill's text. The person's own version wins over the built-in one.
/// Answers `(ok, summary, text for the model)`.
pub async fn open(tb: &mut Toolbox, args: &Value) -> (bool, String, String) {
    let Some(shelf) = tb.shelf.clone() else {
        return (
            false,
            "no skills".into(),
            "Error: there are no skills.".into(),
        );
    };
    let asked = args["name"].as_str().unwrap_or("").trim();
    if asked.is_empty() {
        return (true, "listed".into(), shelf.listing());
    }
    let Some(skill) = shelf.find(asked).filter(|s| s.on).cloned() else {
        return (
            false,
            "no such skill".into(),
            format!(
                "Error: there is no skill named `{}` that's on. {}\nIf none fits, go on without one.",
                one_line(asked, 80),
                shelf.listing()
            ),
        );
    };
    let mut hash = None;
    let mut text = None;
    if skill.source != Source::BuiltIn {
        if let Some((dotted, _)) = store_tool(tb, "skills.read") {
            let server = dotted.split('.').next().unwrap_or("").to_string();
            if let Some(session) = tb.session(&server) {
                let read = session
                    .call("skills.read", json!({"name": skill.name}))
                    .await;
                if let Ok(r) = read {
                    if !r["isError"].as_bool().unwrap_or(false) {
                        let doc = mcp::result_json(&r).unwrap_or(Value::Null);
                        text = doc["body"].as_str().map(|b| b.trim().to_string());
                        hash = doc["hash"].as_str().map(str::to_string);
                    }
                }
            }
        }
    }
    let text = match text.or_else(|| built_in_named(&skill.name).map(|b| b.text.clone())) {
        Some(t) => t,
        None => {
            return (
                false,
                "could not be read".into(),
                "Error: that skill couldn't be read. Do the task without it.".into(),
            )
        }
    };
    let mut cut = text.len().min(MAX_TEXT_BYTES);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = planloop_contract::redact_secrets(&text[..cut]);
    if let Some(hash) = hash {
        out.push_str(&format!(
            "\n\n(Only if the user asks you to change this skill: save it with overwrite true and expected_hash {hash}.)"
        ));
    }
    (true, format!("opened {}", skill.name), out)
}

/// What a page tool call comes to: a file name, its title and the page, or what to tell the
/// model.
pub fn page(tb: &Toolbox, args: &Value) -> Result<Page, String> {
    let asked = args["skill"].as_str().unwrap_or("").trim();
    let on = tb
        .shelf
        .as_ref()
        .and_then(|s| s.find(asked))
        .is_some_and(|s| s.on && s.name == SPLIT);
    if !on {
        return Err(format!(
            "there is no page for `{}`. Only {SPLIT} comes with one.",
            one_line(asked, 80)
        ));
    }
    // Some models send an object as text.
    let data = match &args["data"] {
        Value::String(s) => serde_json::from_str(s)
            .map_err(|e| format!("`data` isn't valid JSON ({e}). Send it as an object."))?,
        v => v.clone(),
    };
    crate::check::page(&data)
}

/// A page ready to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub file: String,
    pub title: String,
    pub html: String,
}

/// The built-in skill a message plainly asks for, so nothing else has to decide: a photo and
/// "split this bill". Everything less plain is left to the model, which sees the list.
pub fn plainly_asks_for(content: &str, atts: &[Meta]) -> Option<&'static str> {
    if !atts.iter().any(Meta::is_image) {
        return None;
    }
    let lower = content.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let split = words.iter().any(|w| {
        matches!(
            *w,
            "split" | "splits" | "splitting" | "splitter" | "divide" | "divides"
        )
    });
    let bill = words.iter().any(|w| {
        matches!(
            *w,
            "bill" | "check" | "cheque" | "receipt" | "tab" | "dinner" | "lunch" | "brunch"
        )
    });
    (split && bill).then_some(SPLIT)
}

/// What the request itself says when it plainly asks for a skill. `writes`: the turn may write
/// files, which is the way out when the tools can't be reached.
pub fn pointer(name: &str, open: &str, writes: bool) -> String {
    let otherwise = if writes {
        " Only if that tool can't be reached, make it yourself as one self-contained HTML file in the current folder."
    } else {
        ""
    };
    format!(
        "[Skill]\nThis looks like your skill {name}. If it is, call {open} with that name first and do what it says, instead of writing a page yourself.{otherwise}\n[/Skill]"
    )
}

impl Engine {
    /// `skill.page`: writes the page into the conversation's folder and shows it as a card.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn skill_page(
        &self,
        conv: &str,
        run: &str,
        tc: &str,
        toolbox: &Toolbox,
        args: &Value,
        cfg: Option<&crate::config::Config>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> (bool, String, String) {
        let page = match page(toolbox, args) {
            Ok(p) => p,
            Err(why) => return (false, one_line(&why, 200), format!("Error: {why}")),
        };
        let Some(root) = cfg.and_then(|c| crate::preview::conv_root(&self.paths, c, conv)) else {
            let why = "there is no folder to keep the page in";
            return (false, why.into(), format!("Error: {why}."));
        };
        let file = root.join(&page.file);
        let html = page.html.clone();
        let wrote =
            tokio::task::spawn_blocking(move || crate::util::atomic_write(&file, html.as_bytes()))
                .await;
        if !matches!(wrote, Ok(Ok(()))) {
            let why = "the page couldn't be saved";
            return (false, why.into(), format!("Error: {why}."));
        }
        let shown = json!({"path": page.file, "title": page.title});
        self.note_project_write(conv, run, &shown, cfg).await;
        self.preview_tool(
            conv,
            run,
            tc,
            crate::preview::USER_SHOW,
            &shown,
            cfg,
            cancel,
        )
        .await
    }

    /// The person's own skills, from the memory store, through a session of its own. Null when
    /// there is no store; an error when it can't be asked.
    async fn with_store<T>(
        &self,
        ask: impl AsyncFnOnce(&mut mcp::Session) -> Result<T, ApiError>,
    ) -> Result<Option<T>, ApiError> {
        let cfg = self.load_config().map_err(|e| ApiError::new(400, e))?;
        let mut servers: Vec<_> = cfg
            .tools
            .mcp_servers
            .iter()
            .filter(|(_, s)| s.trust == "host" && !s.is_remote())
            .collect();
        servers.sort_by_key(|(name, _)| *name != "musterbook");
        for (name, srv) in servers {
            let Ok(mut s) = mcp::Session::start(name, srv).await else {
                if name == "musterbook" {
                    return Err(ApiError::new(
                        502,
                        "the skills you saved can't be read right now",
                    ));
                }
                continue;
            };
            if !s.tools.iter().any(|t| t["name"] == "skills.list") {
                s.stop().await;
                continue;
            }
            let r = ask(&mut s).await;
            s.stop().await;
            return r.map(Some);
        }
        Ok(None)
    }

    async fn shelf(&self) -> Result<Shelf, ApiError> {
        let theirs = self
            .with_store(async |s: &mut mcp::Session| store_call(s, "skills.list", json!({})).await)
            .await?
            .unwrap_or(Value::Null);
        Ok(Shelf::new(&theirs, &off(&self.paths)))
    }

    /// `GET /v1/skills`: every skill, on or off. When the person's own can't be read, the
    /// built-in ones still come, with `problem`.
    pub async fn list_skills(&self) -> Result<Value, ApiError> {
        let (shelf, problem) = match self.shelf().await {
            Ok(s) => (s, None),
            Err(e) => (Shelf::new(&Value::Null, &off(&self.paths)), Some(e.1)),
        };
        let mut v = json!({"skills": shelf.skills.iter().map(Skill::json).collect::<Vec<_>>()});
        if let Some(p) = problem {
            v["problem"] = json!(p);
        }
        Ok(v)
    }

    /// `PUT /v1/skills/{name}` `{"on": bool}`: from the next message on.
    pub async fn set_skill(&self, name: &str, on: bool) -> Result<Value, ApiError> {
        let known = built_in_named(name).is_some()
            || off(&self.paths).contains(name)
            || self.shelf().await?.skills.iter().any(|s| s.name == name);
        if !known {
            return Err(ApiError::new(404, "there is no such skill"));
        }
        set_off(&self.paths, name, !on).map_err(|e| ApiError::new(500, e))?;
        self.list_skills().await
    }

    /// `DELETE /v1/skills/{name}`: removes the person's own skill, or their version of a
    /// built-in one (which brings the built-in one back). A built-in one can only be off.
    pub async fn remove_skill(&self, name: &str) -> Result<Value, ApiError> {
        let shelf = self.shelf().await?;
        let Some(skill) = shelf.skills.iter().find(|s| s.name == name) else {
            return Err(ApiError::new(404, "there is no such skill"));
        };
        if skill.source == Source::BuiltIn {
            return Err(ApiError::new(
                409,
                "this skill comes with Kip. Turn it off instead",
            ));
        }
        self.with_store(async |s: &mut mcp::Session| {
            store_call(s, "skills.delete", json!({"name": name})).await
        })
        .await?;
        if skill.source == Source::Yours {
            // One saved later under the same name starts on.
            set_off(&self.paths, name, false).map_err(|e| ApiError::new(500, e))?;
        }
        self.list_skills().await
    }
}

async fn store_call(s: &mut mcp::Session, tool: &str, args: Value) -> Result<Value, ApiError> {
    let r = s
        .call(tool, args)
        .await
        .map_err(|e| ApiError::new(502, planloop_contract::redact_secrets(&e)))?;
    if r["isError"].as_bool().unwrap_or(false) {
        return Err(ApiError::new(
            502,
            planloop_contract::redact_secrets(&mcp::result_text(&r)),
        ));
    }
    Ok(mcp::result_json(&r).unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_names() -> BTreeSet<String> {
        BTreeSet::new()
    }

    fn store(skills: &[(&str, &str)]) -> Value {
        json!({"count": skills.len(), "skills": skills
            .iter()
            .map(|(n, d)| json!({"name": n, "description": d, "path": format!("skills/{n}/SKILL.md")}))
            .collect::<Vec<_>>()})
    }

    #[test]
    fn the_starter_set_is_complete_and_names_no_building_block() {
        let set = built_in();
        assert_eq!(set.len(), 6);
        assert_eq!(set[0].name, SPLIT, "splitting the check comes first");
        let mut names = BTreeSet::new();
        for s in set {
            assert!(names.insert(&s.name), "{} twice", s.name);
            assert!(
                s.name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{}",
                s.name
            );
            assert!(
                !s.title.is_empty() && !s.text.starts_with("---"),
                "{}",
                s.name
            );
            // Short enough to be sent whole with every message.
            assert!(
                (40..=170).contains(&s.description.len()),
                "{}: {}",
                s.name,
                s.description.len()
            );
            assert!(
                (40..=140).contains(&s.summary.len()),
                "{}: {}",
                s.name,
                s.summary.len()
            );
            assert!(s.text.len() < 3000, "{}: {}", s.name, s.text.len());
            let all =
                format!("{} {} {} {}", s.title, s.description, s.summary, s.text).to_lowercase();
            for word in [
                "planloop",
                "exeat",
                "musterbook",
                "hashmark",
                "shipyard",
                "sandbox",
                "claude",
                "\u{2014}",
            ] {
                assert!(!all.contains(word), "{word:?} in {}", s.name);
            }
        }
    }

    #[test]
    fn what_a_skill_says_about_its_page_is_true() {
        let text = &built_in()[0].text;
        let from = text.find("```json").unwrap() + 7;
        let to = text[from..].find("```").unwrap() + from;
        let data: Value = serde_json::from_str(&text[from..to]).unwrap();
        crate::check::page(&data).expect("the example adds up");
        assert!(text.contains(&function_name(SKILL_PAGE)));
        for key in ["tax_included", "unsure", "accept_difference", "extras"] {
            assert!(text.contains(key), "{key}");
        }
    }

    #[test]
    fn the_persons_version_wins_and_others_are_theirs() {
        let shelf = Shelf::new(
            &store(&[
                ("musterbook", "Use the store"),
                ("plan-dinners", "Vegetarian dinners for four"),
                ("water-the-plants", "Which plants need water today"),
            ]),
            &["write-a-reply".to_string()].into(),
        );
        assert_eq!(shelf.skills.len(), 7);
        let dinners = shelf.find("Plan Dinners").unwrap();
        assert_eq!(dinners.source, Source::Changed);
        assert_eq!(dinners.title, "Plan Dinners");
        assert_eq!(dinners.description, "Vegetarian dinners for four");
        let plants = shelf.find("water-the-plants").unwrap();
        assert_eq!(
            (plants.source, plants.title.as_str()),
            (Source::Yours, "Water the plants")
        );
        assert!(!shelf.find("write-a-reply").unwrap().on);
        assert!(shelf.find("musterbook").is_none());
        assert_eq!(title("split-the-check"), "Split the Check");
        assert_eq!(title("water-the-plants"), "Water the plants");

        let p = shelf.prompt(
            "skill__open",
            Some("skill__page"),
            Some("memory__skills__write"),
        );
        assert!(
            p.contains("- plan-dinners: Vegetarian dinners for four"),
            "{p}"
        );
        assert!(p.contains("- water-the-plants: "), "{p}");
        assert!(
            !p.contains("write-a-reply"),
            "an off skill isn't offered: {p}"
        );
        assert!(!p.contains("Musterbook"), "{p}");
    }

    #[test]
    fn the_list_stays_within_its_room() {
        let every = Shelf::new(&Value::Null, &no_names());
        let p = every.prompt(
            "skill__open",
            Some("skill__page"),
            Some("memory__skills__write"),
        );
        assert!(p.len() <= MAX_PROMPT_BYTES, "{}", p.len());
        for s in built_in() {
            assert!(p.contains(&s.description), "{} is cut: {p}", s.name);
        }
        let names: Vec<String> = (0..60).map(|i| format!("my-own-skill-{i}")).collect();
        let many: Vec<(&str, &str)> = names
            .iter()
            .map(|n| {
                (
                    n.as_str(),
                    "Does something this person set up, told at some length so that it takes room",
                )
            })
            .collect();
        let p =
            Shelf::new(&store(&many), &no_names()).prompt("skill__open", Some("skill__page"), None);
        assert!(p.len() <= MAX_PROMPT_BYTES, "{}", p.len());
        assert!(
            p.contains("my-own-skill-0") && p.contains(" more: skill__open without a name"),
            "{p}"
        );
    }

    #[test]
    fn a_photo_and_splitting_a_bill_is_plain() {
        let photo: Meta = serde_json::from_value(json!({"id": "att_1", "name": "Photo.jpeg", "type": "image/jpeg", "size": 1, "kind": "image", "created": "2026-12-22T00:00:00Z"})).unwrap();
        let photo = [photo];
        for yes in [
            "Make a web page that splits this bill up and lets me check of which items I\u{2019}m paying for.",
            "split this check",
            "Can you divide the receipt between us?",
        ] {
            assert_eq!(plainly_asks_for(yes, &photo), Some(SPLIT), "{yes}");
            assert_eq!(plainly_asks_for(yes, &[]), None, "no photo: {yes}");
        }
        for no in [
            "What does this bill say?",
            "How much do I owe on this bill?",
            "Split this picture in two",
            "Make me a page with this photo",
        ] {
            assert_eq!(plainly_asks_for(no, &photo), None, "{no}");
        }
    }

    #[test]
    fn off_is_kept_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        assert!(is_on(&paths, SPLIT));
        set_off(&paths, SPLIT, true).unwrap();
        set_off(&paths, "plan-dinners", true).unwrap();
        assert!(!is_on(&paths, SPLIT));
        set_off(&paths, SPLIT, false).unwrap();
        assert!(is_on(&paths, SPLIT) && !is_on(&paths, "plan-dinners"));
        set_off(&paths, "plan-dinners", false).unwrap();
        assert!(crate::settings::read_value(&paths, OFF_KEY).is_null());
    }
}
