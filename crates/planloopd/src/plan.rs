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

    /// Create a new plan for a conversation. The file name is unique under `plans/`.
    pub fn create(
        paths: &Paths,
        conv: &str,
        run: &str,
        first_message: &str,
    ) -> Result<Self, String> {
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
            if !p.exists() {
                break p;
            }
            n += 1;
        };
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
            "# {}\n\nPlanloop keeps this plan. Tick a box, add a step, or reword one; Planloop reads your edits before it answers.\n\n",
            if title.is_empty() { "Chat".to_string() } else { title }
        );
        let doc = Self {
            rel: paths.rel(&path),
            path,
            front,
            body,
        };
        doc.save()?;
        Ok(doc)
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

#[cfg(test)]
mod tests {
    use super::*;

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
