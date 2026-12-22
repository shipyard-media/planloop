//! Plan files: `plans/<date>-<slug>.md`, one per conversation in M2.
//!
//! Planloop owns the front matter and step ids. A person may tick boxes, add or reword steps,
//! and Planloop re-reads the file before every model call. Every write is load, change,
//! validate, then an atomic rename, retried if the file changed underneath.

use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use planloop_contract::{
    parse_front_matter, parse_plan_steps, validate_front_matter, FrontMatterKind, PlanStep,
};
use serde_json::Value;
use serde_yaml_ng::{Mapping, Value as Yaml};

use crate::paths::Paths;
use crate::util::{atomic_write, new_id, now_ts, one_line, slugify};

/// The end of a step's checkbox ("- [ ]" or "- [x]") on a line, on a character boundary, or
/// None if the line has no checkbox. A hand-edited line may have any character after "- [".
fn box_end(line: &str) -> Option<usize> {
    let i = line.find("- [")?;
    let rest = &line[i + 3..];
    let close = rest.find(']')?;
    Some(i + 3 + close + 1)
}

/// Marks a step whose text was longer than STEP_TEXT_MAX and was cut.
/// The line a new plan file opens with, under its title.
pub const INTRO: &str = "Planloop keeps this plan. Tick a box, add a step, or reword one; Planloop reads your edits before it answers.";

pub const CUT_MARK: &str = " [step text cut]";

/// A step's text as stored, cut only past STEP_TEXT_MAX, and then visibly.
pub fn step_text(text: &str, max: usize) -> String {
    let line = one_line(text, usize::MAX);
    if line.chars().count() <= max {
        line
    } else {
        let mut s: String = line.chars().take(max).collect();
        s.push_str(CUT_MARK);
        s
    }
}

/// The longest step text kept, in the plan file and in the run's own copy alike. Steps are checked
/// against their full text (targets, the reply half of a write-and-reply step), so it is not cut
/// short for display.
pub const STEP_TEXT_MAX: usize = 1000;

/// The longest moved step: the step, " (address moved to ", a path of up to 200 characters, ")".
pub const MOVED_TEXT_MAX: usize = STEP_TEXT_MAX + 19 + 200 + 1;

#[derive(Debug, Clone)]
pub struct PlanDoc {
    pub path: PathBuf,
    pub rel: String,
    pub front: Mapping,
    pub body: String,
}

fn stamp(p: &PathBuf) -> Option<(SystemTime, u64)> {
    fs::metadata(p)
        .ok()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

impl PlanDoc {
    pub fn load(paths: &Paths, rel: &str) -> Result<Self, String> {
        let path = paths.home.join(rel);
        let text = fs::read_to_string(&path).map_err(|e| format!("{rel}: {e}"))?;
        let problems = validate_front_matter(FrontMatterKind::Plan, &text);
        if !problems.is_empty() {
            return Err(format!("{rel}: {}", problems.join("; ")));
        }
        let (fm, body) = parse_front_matter(&text).map_err(|e| format!("{rel}: {e}"))?;
        let front = match serde_yaml_ng::to_value(&fm).map_err(|e| e.to_string())? {
            Yaml::Mapping(m) => m,
            _ => return Err(format!("{rel}: front matter is not a mapping")),
        };
        Ok(Self {
            path,
            rel: rel.to_string(),
            front,
            body: body.to_string(),
        })
    }

    /// Reserve a unique plan relative path (`plans/<date>-<slug>.md`) without writing to disk.
    pub fn reserve_path(
        paths: &Paths,
        first_message: &str,
        reserved_rels: &std::collections::HashSet<String>,
    ) -> Result<String, String> {
        let date = jiff::Zoned::now().strftime("%Y-%m-%d").to_string();
        let slug = slugify(first_message);
        let dir = paths.plans();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut n = 1;
        let path = loop {
            let name = if n == 1 {
                format!("{date}-{slug}.md")
            } else {
                format!("{date}-{slug}-{n}.md")
            };
            let p = dir.join(name);
            let rel = paths.rel(&p);
            if reserved_rels.contains(&rel) || p.exists() {
                n += 1;
                continue;
            }
            // Claim the name on disk right now (O_EXCL), so two conversations that start close
            // together with the same first message never reserve the same plan file. The empty
            // placeholder is replaced by the plan itself when it is created at this path.
            match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(_) => break p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    n += 1;
                }
                Err(e) => return Err(format!("{}: {e}", p.display())),
            }
        };
        Ok(paths.rel(&path))
    }

    /// Create a new plan at an already-reserved relative path (`plans/...`).
    pub fn create_at(
        paths: &Paths,
        rel: &str,
        conv: &str,
        run: &str,
        first_message: &str,
    ) -> Result<Self, String> {
        let path = paths.home.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let title = one_line(first_message, 72);
        let now = now_ts();
        let mut front = Mapping::new();
        for (k, v) in [
            ("schema", Yaml::from(1)),
            ("id", Yaml::from(new_id("plan_"))),
            ("status", Yaml::from("active")),
            ("conv", Yaml::from(conv)),
            ("owner", Yaml::from("planloop")),
            ("run", Yaml::from(run)),
            ("title", Yaml::from(title.clone())),
            ("created", Yaml::from(now.clone())),
            ("updated", Yaml::from(now)),
        ] {
            front.insert(Yaml::from(k), v);
        }
        let body = format!(
            "# {}\n\n{INTRO}\n\n",
            if title.is_empty() {
                "Chat".to_string()
            } else {
                title
            }
        );
        let doc = Self {
            rel: rel.to_string(),
            path,
            front,
            body,
        };
        doc.save()?;
        Ok(doc)
    }

    /// Create a new plan for a conversation. The file name is unique under `plans/`.
    pub fn create(
        paths: &Paths,
        conv: &str,
        run: &str,
        first_message: &str,
    ) -> Result<Self, String> {
        let rel = Self::reserve_path(paths, first_message, &std::collections::HashSet::new())?;
        Self::create_at(paths, &rel, conv, run, first_message)
    }

    pub fn render(&self) -> Result<String, String> {
        let yaml = serde_yaml_ng::to_string(&self.front).map_err(|e| e.to_string())?;
        Ok(format!("---\n{yaml}---\n{}", self.body))
    }

    /// Validate, then write atomically. Never writes a plan the contract would reject.
    pub fn save(&self) -> Result<(), String> {
        let text = self.render()?;
        let problems = validate_front_matter(FrontMatterKind::Plan, &text);
        if !problems.is_empty() {
            return Err(format!(
                "refusing to write invalid plan {}: {}",
                self.rel,
                problems.join("; ")
            ));
        }
        atomic_write(&self.path, text.as_bytes()).map_err(|e| format!("{}: {e}", self.rel))
    }

    pub fn set(&mut self, key: &str, value: impl Into<Yaml>) {
        self.front.insert(Yaml::from(key), value.into());
    }

    pub fn steps(&self) -> Vec<PlanStep> {
        parse_plan_steps(&self.body)
    }

    pub fn next_step_id(&self) -> String {
        let used: Vec<u32> = self
            .steps()
            .iter()
            .filter_map(|s| s.id.as_deref()?.strip_prefix('s')?.parse::<u32>().ok())
            .collect();
        let max = used.iter().copied().max().unwrap_or(0);
        // A hand-edited id of s4294967295 must not overflow: take the lowest unused number.
        let next = max
            .checked_add(1)
            .or_else(|| (1..=u32::MAX).find(|n| !used.contains(n)))
            .unwrap_or(1);
        format!("s{next}")
    }

    /// Insert a step after the last task-list item, or at the end.
    pub fn add_step(&mut self, text: &str, id: &str) {
        let text = step_text(text, STEP_TEXT_MAX)
            .replace("<!--", "&lt;!--")
            .replace("-->", "--&gt;");
        let item = format!("- [ ] {text} <!-- step:{id} -->");
        let mut lines: Vec<String> = self.body.lines().map(str::to_string).collect();
        match self.steps().last() {
            Some(last) => lines.insert(last.line, item),
            None => {
                while lines.last().is_some_and(|l| l.trim().is_empty()) {
                    lines.pop();
                }
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.push(item);
            }
        }
        self.body = lines.join("\n") + "\n";
    }

    /// Insert a step right after the step with id after_id, as a sub-step of a top-level step
    /// or a sibling of a sub-step. Appends at the end when after_id is gone.
    pub fn insert_step_after(&mut self, after_id: &str, text: &str, id: &str) {
        let text = step_text(text, STEP_TEXT_MAX)
            .replace("<!--", "&lt;!--")
            .replace("-->", "--&gt;");
        let marker = format!("<!-- step:{after_id} -->");
        let mut lines: Vec<String> = self.body.lines().map(str::to_string).collect();
        match lines.iter().position(|l| l.contains(&marker)) {
            Some(i) => {
                let indent = lines[i].len() - lines[i].trim_start().len();
                let pad = if indent == 0 { 2 } else { indent };
                lines.insert(
                    i + 1,
                    format!("{}- [ ] {text} <!-- step:{id} -->", " ".repeat(pad)),
                );
                self.body = lines.join("\n") + "\n";
            }
            None => self.add_step(&text, id),
        }
    }

    /// Replace the text of the step with this id, keeping its box, id and indent. Returns false
    /// if the step is gone. Used when a step has to be redirected, so the step stays open and
    /// keeps the evidence rules of its new text.
    pub fn set_step_text(&mut self, id: &str, text: &str) -> bool {
        let text = step_text(text, MOVED_TEXT_MAX)
            .replace("<!--", "&lt;!--")
            .replace("-->", "--&gt;");
        let marker = format!("<!-- step:{id} -->");
        let mut hit = false;
        let lines: Vec<String> = self
            .body
            .lines()
            .map(|l| {
                if !hit && l.contains(&marker) {
                    if let Some(end) = box_end(l) {
                        hit = true;
                        return format!("{} {text} {marker}", &l[..end]);
                    }
                }
                l.to_string()
            })
            .collect();
        if hit {
            self.body = lines.join("\n") + "\n";
        }
        hit
    }

    /// Tick the step with this id. Returns false if a person removed it.
    pub fn tick(&mut self, id: &str) -> bool {
        self.tick_with(id, None)
    }

    /// Tick a step and record what showed it was done: `<!-- evidence: tc_… -->` after the step
    /// marker (a tool call id, or `reply` for a final-reply step). Readers that do not know the
    /// comment skip it.
    pub fn tick_with(&mut self, id: &str, evidence: Option<&str>) -> bool {
        let marker = format!("<!-- step:{id} -->");
        let note = evidence
            .map(|e| {
                e.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ',')
                    .collect::<String>()
            })
            .filter(|e| !e.is_empty())
            .map(|e| format!(" <!-- evidence: {e} -->"));
        let mut hit = false;
        let lines: Vec<String> = self
            .body
            .lines()
            .map(|l| {
                if !hit && l.contains(&marker) && l.contains("- [ ]") {
                    hit = true;
                    let mut l = l.replacen("- [ ]", "- [x]", 1);
                    if let Some(n) = &note {
                        if !l.contains("<!-- evidence:") {
                            l.push_str(n);
                        }
                    }
                    l
                } else {
                    l.to_string()
                }
            })
            .collect();
        if hit {
            self.body = lines.join("\n") + "\n";
        }
        hit || self.body.contains(&marker)
    }
}

/// Most items one `plan.update` call may write.
pub const MAX_PLAN_ITEMS: usize = 50;
/// Longest `plan.update` explanation accepted.
pub const MAX_EXPLANATION: usize = 2000;

/// The status of one `plan.update` item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Pending,
    InProgress,
    Done,
}

/// One item of the model's own checklist (`plan.update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub text: String,
    pub status: ItemStatus,
}

/// Check `plan.update` arguments exactly: `{"plan": [{"text", "status"}, …], "explanation"?}`
/// and nothing else. A call that does not fit is refused with the reason; nothing is guessed.
pub fn parse_update(args: &Value) -> Result<Vec<PlanItem>, String> {
    let obj = args
        .as_object()
        .ok_or("the arguments must be a JSON object with a `plan` list")?;
    if let Some(k) = obj.keys().find(|k| *k != "plan" && *k != "explanation") {
        return Err(format!(
            "unknown field `{}`; the fields are `plan` and `explanation`",
            one_line(k, 40)
        ));
    }
    if let Some(e) = obj.get("explanation") {
        let e = e.as_str().ok_or("`explanation` must be a string")?;
        if e.chars().count() > MAX_EXPLANATION {
            return Err(format!(
                "`explanation` is longer than {MAX_EXPLANATION} characters"
            ));
        }
    }
    let list = obj
        .get("plan")
        .ok_or("`plan` is required: the whole checklist")?
        .as_array()
        .ok_or("`plan` must be a list of items")?;
    if list.is_empty() {
        return Err("`plan` is empty; send the whole checklist".into());
    }
    if list.len() > MAX_PLAN_ITEMS {
        return Err(format!(
            "`plan` has {} items; at most {MAX_PLAN_ITEMS}",
            list.len()
        ));
    }
    let mut items = Vec::with_capacity(list.len());
    for (i, v) in list.iter().enumerate() {
        let n = i + 1;
        let item = v
            .as_object()
            .ok_or_else(|| format!("item {n} must be an object with `text` and `status`"))?;
        if let Some(k) = item.keys().find(|k| *k != "text" && *k != "status") {
            return Err(format!(
                "item {n} has an unknown field `{}`; the fields are `text` and `status`",
                one_line(k, 40)
            ));
        }
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("item {n} needs `text` as a string"))?
            .trim();
        if text.is_empty() {
            return Err(format!("item {n} has empty `text`"));
        }
        if text.chars().any(char::is_control) {
            return Err(format!("item {n}: `text` must be one line"));
        }
        if text.chars().count() > STEP_TEXT_MAX {
            return Err(format!(
                "item {n}: `text` is longer than {STEP_TEXT_MAX} characters"
            ));
        }
        let status = match item.get("status").and_then(Value::as_str) {
            Some("pending") => ItemStatus::Pending,
            Some("in_progress") => ItemStatus::InProgress,
            Some("done") => ItemStatus::Done,
            _ => {
                return Err(format!(
                    "item {n} needs `status`: pending, in_progress or done"
                ))
            }
        };
        items.push(PlanItem {
            text: text.to_string(),
            status,
        });
    }
    if items
        .iter()
        .filter(|i| i.status == ItemStatus::InProgress)
        .count()
        > 1
    {
        return Err("at most one item may be in_progress".into());
    }
    Ok(items)
}

impl PlanDoc {
    /// Write the model's checklist under the step `parent` (the run's own step), replacing the
    /// lines with the ids in `old` (what this run's earlier `plan.update` wrote). Lines a person
    /// added stay. A done item is ticked; an in-progress one says so after its text. Returns
    /// the new items' step ids. When `parent` is gone, the items go at the end.
    pub fn set_checklist(
        &mut self,
        parent: &str,
        old: &[String],
        items: &[PlanItem],
    ) -> Vec<String> {
        let olds: Vec<String> = old.iter().map(|id| format!("<!-- step:{id} -->")).collect();
        let mut lines: Vec<String> = self
            .body
            .lines()
            .filter(|l| !olds.iter().any(|m| l.contains(m.as_str())))
            .map(str::to_string)
            .collect();
        self.body = lines.join("\n") + "\n";
        let marker = format!("<!-- step:{parent} -->");
        let at = lines.iter().position(|l| l.contains(&marker));
        let pad = match at {
            Some(i) => lines[i].len() - lines[i].trim_start().len() + 2,
            None => 0,
        };
        if at.is_none() {
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
        }
        let mut next = self
            .next_step_id()
            .strip_prefix('s')
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(1);
        let used: Vec<String> = self.steps().into_iter().filter_map(|s| s.id).collect();
        let mut ids = Vec::with_capacity(items.len());
        let mut added = Vec::with_capacity(items.len());
        for item in items {
            while used.contains(&format!("s{next}")) {
                next = next.wrapping_add(1).max(1);
            }
            let id = format!("s{next}");
            next = next.wrapping_add(1).max(1);
            let text = step_text(&item.text, STEP_TEXT_MAX)
                .replace("<!--", "&lt;!--")
                .replace("-->", "--&gt;");
            let (mark, note) = match item.status {
                ItemStatus::Done => ("x", ""),
                ItemStatus::InProgress => (" ", " (in progress)"),
                ItemStatus::Pending => (" ", ""),
            };
            added.push(format!(
                "{}- [{mark}] {text}{note} <!-- step:{id} -->",
                " ".repeat(pad)
            ));
            ids.push(id);
        }
        let at = at.map(|i| i + 1).unwrap_or(lines.len());
        lines.splice(at..at, added);
        self.body = lines.join("\n") + "\n";
        ids
    }
}

/// Load, change, save; retry if a person saved the file between our read and our rename.
pub fn update(paths: &Paths, rel: &str, f: impl Fn(&mut PlanDoc)) -> Result<PlanDoc, String> {
    for _ in 0..5 {
        let mut doc = PlanDoc::load(paths, rel)?;
        let before = stamp(&doc.path);
        f(&mut doc);
        doc.set("updated", now_ts());
        if stamp(&doc.path) != before {
            continue;
        }
        doc.save()?;
        return Ok(doc);
    }
    Err(format!(
        "{rel} kept changing while Planloop tried to update it"
    ))
}

/// What the apps show of a conversation's plan: the checklist for the latest request. The
/// latest request is the last top-level step (each run adds one); its checklist is the indented
/// steps under it. A request with no sub-steps has an empty list, and the apps show nothing.
///
/// `{"title", "steps": [{"id", "text", "state"}], "done", "total"}`. `state` is `done`,
/// `active` or `pending`. While `running`, the step marked in progress, or else the first open
/// one, is `active`; once the run has ended nothing is. Step text is cleaned for people: no
/// `(read)`-style tag, no "(in progress)" note, no escaped comment marks.
pub fn client_view(doc: &PlanDoc, running: bool) -> Value {
    let lines: Vec<&str> = doc.body.lines().collect();
    let indent = |line: usize| {
        lines
            .get(line.saturating_sub(1))
            .map(|l| l.len() - l.trim_start().len())
            .unwrap_or(0)
    };
    let steps = doc.steps();
    let top = steps.iter().rposition(|s| indent(s.line) == 0);
    let (title, kids): (String, Vec<&PlanStep>) = match top {
        Some(i) => (
            // The request in the person's own words: escapes undone, nothing else changed.
            steps[i]
                .text
                .replace("&lt;!--", "<!--")
                .replace("--&gt;", "-->"),
            steps[i + 1..]
                .iter()
                .take_while(|s| indent(s.line) > 0)
                .collect(),
        ),
        None => (String::new(), Vec::new()),
    };
    let mut rows: Vec<(String, String, &'static str, bool)> = kids
        .iter()
        .map(|s| {
            let (text, in_progress) = display_text(&s.text);
            let state = if s.done { "done" } else { "pending" };
            (s.id.clone().unwrap_or_default(), text, state, in_progress)
        })
        .collect();
    if running {
        let marked = rows.iter().position(|r| r.2 == "pending" && r.3);
        let first = rows.iter().position(|r| r.2 == "pending");
        if let Some(i) = marked.or(first) {
            rows[i].2 = "active";
        }
    }
    let done = rows.iter().filter(|r| r.2 == "done").count();
    let total = rows.len();
    let steps: Vec<Value> = rows
        .into_iter()
        .map(|(id, text, state, _)| serde_json::json!({"id": id, "text": text, "state": state}))
        .collect();
    serde_json::json!({"title": title, "steps": steps, "done": done, "total": total})
}

/// A step's text for people, and whether it was marked "(in progress)".
fn display_text(raw: &str) -> (String, bool) {
    let mut t = raw
        .trim()
        .replace("&lt;!--", "<!--")
        .replace("--&gt;", "-->");
    if let Some(cut) = t.strip_suffix(CUT_MARK.trim_start()) {
        t = format!("{}\u{2026}", cut.trim_end());
    }
    let in_progress = t.ends_with("(in progress)");
    if in_progress {
        t = t.trim_end_matches("(in progress)").trim_end().to_string();
    }
    for tag in ["(read)", "(change)", "(reply)", "(think)"] {
        if let Some(rest) = t.strip_prefix(tag) {
            t = rest.trim_start().to_string();
            break;
        }
    }
    // A model's checklist item may itself start with a capital letter or not; show it as a
    // sentence.
    let mut chars = t.chars();
    let t = match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => t,
    };
    (t, in_progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_view_shows_the_latest_requests_checklist() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let doc = PlanDoc::create(&paths, "conv_01ABCD", "run_01ABCD", "Old ask").unwrap();
        let mut doc = update(&paths, &doc.rel, |p| {
            p.add_step("Old ask", "s1");
            p.insert_step_after("s1", "(read) old step", "s2");
            p.tick("s2");
            p.tick("s1");
            p.add_step("Build the demo", "s3");
            p.insert_step_after("s3", "(read) Read src/main.rs", "s4");
            p.insert_step_after("s4", "(change) write the fix", "s5");
            p.insert_step_after("s5", "(reply) Say what changed", "s6");
            p.tick("s4");
        })
        .unwrap();
        let v = client_view(&doc, true);
        assert_eq!(v["title"], "Build the demo");
        assert_eq!(v["total"], 3);
        assert_eq!(v["done"], 1);
        let texts: Vec<&str> = v["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            texts,
            vec!["Read src/main.rs", "Write the fix", "Say what changed"]
        );
        let states: Vec<&str> = v["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, vec!["done", "active", "pending"]);
        // Once the run has ended nothing is active.
        let v = client_view(&doc, false);
        assert_eq!(v["steps"][1]["state"], "pending");

        // A checklist from plan.update: its in-progress item is the active one.
        let items = parse_update(&serde_json::json!({"plan": [
            {"text": "look around", "status": "done"},
            {"text": "check the demo loads", "status": "pending"},
            {"text": "write the page", "status": "in_progress"},
        ]}))
        .unwrap();
        doc.set_checklist("s3", &["s4".into(), "s5".into(), "s6".into()], &items);
        let v = client_view(&doc, true);
        assert_eq!(v["steps"][1]["text"], "Check the demo loads");
        assert_eq!(v["steps"][1]["state"], "pending");
        assert_eq!(v["steps"][2]["text"], "Write the page");
        assert_eq!(v["steps"][2]["state"], "active");

        // A request with no sub-steps shows nothing.
        doc.add_step("Just a question", "s20");
        let v = client_view(&doc, true);
        assert_eq!(v["title"], "Just a question");
        assert_eq!(v["total"], 0);
    }

    #[test]
    fn create_add_tick_and_keep_human_edits() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let doc =
            PlanDoc::create(&paths, "conv_01ABCD", "run_01ABCD", "Fix the billing test").unwrap();
        assert!(doc.rel.starts_with("plans/") && doc.rel.ends_with("-fix-the-billing-test.md"));
        let doc = update(&paths, &doc.rel, |p| {
            let id = p.next_step_id();
            p.add_step("Fix the billing test", &id);
        })
        .unwrap();
        // A person adds a step by hand.
        let text = fs::read_to_string(&doc.path).unwrap() + "- [ ] a human step\n";
        fs::write(&doc.path, text).unwrap();
        let doc = update(&paths, &doc.rel, |p| {
            p.tick("s1");
            let id = p.next_step_id();
            p.add_step("second <!-- sneaky -->", &id);
        })
        .unwrap();
        let text = fs::read_to_string(&doc.path).unwrap();
        assert!(
            text.contains("- [x] Fix the billing test <!-- step:s1 -->"),
            "{text}"
        );
        assert!(text.contains("- [ ] a human step"), "{text}");
        assert!(text.contains("<!-- step:s2 -->"));
        assert!(validate_front_matter(FrontMatterKind::Plan, &text).is_empty());
        // Planned sub-steps go under their run's step, in order, and tick like any step.
        let doc = update(&paths, &doc.rel, |p| {
            p.insert_step_after("s1", "read the file", "s3");
            p.insert_step_after("s3", "write the fix", "s4");
            p.tick("s3");
        })
        .unwrap();
        let text = fs::read_to_string(&doc.path).unwrap();
        assert!(
            text.contains("<!-- step:s1 -->\n  - [x] read the file <!-- step:s3 -->\n  - [ ] write the fix <!-- step:s4 -->"),
            "{text}"
        );
        assert_eq!(doc.steps().len(), 5);
        // A step ticked with evidence records it in a second comment, and the parser reads it.
        let doc = update(&paths, &doc.rel, |p| {
            p.tick_with("s4", Some("tc_01XYZ"));
        })
        .unwrap();
        let text = fs::read_to_string(&doc.path).unwrap();
        assert!(
            text.contains("- [x] write the fix <!-- step:s4 --> <!-- evidence: tc_01XYZ -->"),
            "{text}"
        );
        assert_eq!(
            doc.steps()
                .iter()
                .find(|s| s.id.as_deref() == Some("s4"))
                .unwrap()
                .evidence
                .as_deref(),
            Some("tc_01XYZ")
        );
        // A step can be redirected in place: the box, id and indent stay, the text changes.
        let doc = update(&paths, &doc.rel, |p| {
            assert!(p.set_step_text("s3", "GET /api/v2 <!-- evil --> instead"));
            assert!(!p.set_step_text("s99", "x"));
        })
        .unwrap();
        let text = fs::read_to_string(&doc.path).unwrap();
        assert!(
            text.contains("  - [x] GET /api/v2 &lt;!-- evil --&gt; instead <!-- step:s3 -->"),
            "{text}"
        );
        // Second create with the same title gets a new name.
        let again =
            PlanDoc::create(&paths, "conv_01ABCE", "run_01ABCE", "Fix the billing test").unwrap();
        assert!(again.rel.ends_with("-fix-the-billing-test-2.md"));
    }

    #[test]
    fn plan_update_arguments_are_checked_exactly() {
        use serde_json::json;
        let ok = parse_update(&json!({"plan": [
            {"text": " Read the notes ", "status": "done"},
            {"text": "Write out.txt", "status": "in_progress"},
            {"text": "Reply", "status": "pending"}
        ], "explanation": "first pass"}))
        .unwrap();
        assert_eq!(ok.len(), 3);
        assert_eq!(ok[0].text, "Read the notes");
        assert_eq!(ok[1].status, ItemStatus::InProgress);
        let bad = |v: Value| parse_update(&v).unwrap_err();
        assert!(bad(json!([])).contains("JSON object"));
        assert!(bad(json!({})).contains("`plan` is required"));
        assert!(bad(json!({"plan": "do it"})).contains("list"));
        assert!(bad(json!({"plan": []})).contains("empty"));
        assert!(bad(json!({"plan": ["Read the notes"]})).contains("item 1 must be an object"));
        assert!(bad(json!({"plan": [{"text": "a"}]})).contains("`status`"));
        assert!(bad(json!({"plan": [{"text": "a", "status": "completed"}]})).contains("`status`"));
        assert!(bad(json!({"plan": [{"step": "a", "status": "done"}]}))
            .contains("unknown field `step`"));
        assert!(bad(json!({"plan": [{"text": "  ", "status": "done"}]})).contains("empty"));
        assert!(bad(json!({"plan": [{"text": 3, "status": "done"}]})).contains("`text`"));
        assert!(bad(json!({"plan": [{"text": "a\nb", "status": "done"}]})).contains("one line"));
        assert!(
            bad(json!({"plan": [{"text": "x".repeat(STEP_TEXT_MAX + 1), "status": "done"}]}))
                .contains("longer")
        );
        assert!(
            bad(json!({"plan": [{"text": "a", "status": "done"}], "todos": []}))
                .contains("unknown field `todos`")
        );
        assert!(
            bad(json!({"plan": [{"text": "a", "status": "done"}], "explanation": 1}))
                .contains("explanation")
        );
        let two = json!({"plan": [
            {"text": "a", "status": "in_progress"},
            {"text": "b", "status": "in_progress"}
        ]});
        assert!(bad(two).contains("at most one"));
        let many: Vec<Value> = (0..=MAX_PLAN_ITEMS)
            .map(|i| json!({"text": format!("step {i}"), "status": "pending"}))
            .collect();
        assert!(bad(json!({ "plan": many })).contains("at most"));
    }

    #[test]
    fn set_checklist_replaces_its_own_items_and_keeps_human_lines() {
        let mut p = PlanDoc {
            path: PathBuf::new(),
            rel: String::new(),
            front: Mapping::new(),
            body: "# T\n\n- [x] earlier <!-- step:s1 -->\n- [ ] now <!-- step:s2 -->\n- [ ] a human step\n".into(),
        };
        let item = |t: &str, s| PlanItem {
            text: t.into(),
            status: s,
        };
        let ids = p.set_checklist(
            "s2",
            &[],
            &[
                item("Read <!-- x --> notes", ItemStatus::Done),
                item("Write out.txt", ItemStatus::InProgress),
            ],
        );
        assert_eq!(ids, ["s3", "s4"]);
        assert_eq!(
            p.body,
            "# T\n\n- [x] earlier <!-- step:s1 -->\n- [ ] now <!-- step:s2 -->\n  - [x] Read &lt;!-- x --&gt; notes <!-- step:s3 -->\n  - [ ] Write out.txt (in progress) <!-- step:s4 -->\n- [ ] a human step\n"
        );
        // A person adds a sub-step by hand; the next update replaces only the model's items.
        p.body = p.body.replace(
            "(in progress) <!-- step:s4 -->\n",
            "(in progress) <!-- step:s4 -->\n  - [ ] check with Sam\n",
        );
        let ids = p.set_checklist(
            "s2",
            &ids,
            &[
                item("Read notes", ItemStatus::Done),
                item("Write out.txt", ItemStatus::Done),
                item("Reply", ItemStatus::Pending),
            ],
        );
        assert_eq!(ids, ["s3", "s4", "s5"]);
        assert!(
            p.body.contains("- [ ] now <!-- step:s2 -->\n  - [x] Read notes <!-- step:s3 -->\n  - [x] Write out.txt <!-- step:s4 -->\n  - [ ] Reply <!-- step:s5 -->\n  - [ ] check with Sam\n- [ ] a human step\n"),
            "{}",
            p.body
        );
        // The run's step was deleted by a person: the items go at the end, ids stay unique.
        p.body = p.body.replace("- [ ] now <!-- step:s2 -->\n", "");
        let ids = p.set_checklist("s2", &ids, &[item("Reply", ItemStatus::Pending)]);
        assert_eq!(ids, ["s2"]);
        assert!(
            p.body
                .ends_with("- [ ] a human step\n\n- [ ] Reply <!-- step:s2 -->\n"),
            "{}",
            p.body
        );
        let text = format!("---\nschema: 1\nid: plan_01ABCD\nstatus: active\nconv: conv_01ABCD\nowner: planloop\n---\n{}", p.body);
        assert!(validate_front_matter(FrontMatterKind::Plan, &text).is_empty());
    }

    #[test]
    fn set_step_text_handles_multibyte_text_after_the_checkbox() {
        let mut p = PlanDoc {
            path: PathBuf::new(),
            rel: String::new(),
            front: Mapping::new(),
            body: "  - [é] old text <!-- step:s3 -->\n- [→] other <!-- step:s4 -->\n".into(),
        };
        assert!(p.set_step_text("s3", "new text"));
        assert!(p.set_step_text("s4", "second"));
        assert_eq!(
            p.body,
            "  - [é] new text <!-- step:s3 -->\n- [→] second <!-- step:s4 -->\n"
        );
    }

    #[test]
    fn long_steps_are_cut_visibly_and_moved_steps_fit() {
        assert_eq!(step_text("short", STEP_TEXT_MAX), "short");
        let long = "x".repeat(STEP_TEXT_MAX + 5);
        let cut = step_text(&long, STEP_TEXT_MAX);
        assert!(cut.ends_with(CUT_MARK));
        assert_eq!(
            cut.chars().count(),
            STEP_TEXT_MAX + CUT_MARK.chars().count()
        );
        // Worst case: a 1000-character step, the marker text, a 200-character path.
        let moved = format!(
            "{} (address moved to /{})",
            "y".repeat(STEP_TEXT_MAX),
            "p".repeat(199)
        );
        assert_eq!(step_text(&moved, MOVED_TEXT_MAX), moved);
        assert!(" (address moved to ".chars().count() == 19);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn next_step_id_survives_a_hand_edited_max_id() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let doc = PlanDoc::create(&paths, "conv_01ABCF", "run_01ABCF", "Fix it").unwrap();
        let doc = update(&paths, &doc.rel, |p| {
            p.add_step("first", "s4294967295");
            p.add_step("second", "s2");
        })
        .unwrap();
        // u32::MAX + 1 would overflow: the lowest unused number is taken instead.
        assert_eq!(doc.next_step_id(), "s1");
        let doc = update(&paths, &doc.rel, |p| p.add_step("third", "s1")).unwrap();
        assert_eq!(doc.next_step_id(), "s3");
    }
}
