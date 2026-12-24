//! How much one request may use before the person is asked (shipyard-media/kip#219).
//!
//! A model behind a key charges by use, and a long job can use a lot. When a request nears the
//! amount set for it ($5 to begin with), its run is held where it is and the person gets a
//! question with buttons: add as much again, take the limit off this request, set their own
//! total, or finish now. The same run then goes on. When nobody answers in [`WAIT`], it ends
//! with what it found (`long_run::Stop::Spend`).
//!
//! - Counted per run, so a coding job is one request, its planning and reviews included. Models
//!   on this Mac and coding agents on a plan have no price per use and never count.
//! - The amount is `request_limit_usd` in `settings.json`: a number, or `false` for none. An app
//!   reads it as `request_limit` in `GET /v1/usage` and sets it with
//!   `PUT /v1/usage/request-limit` `{"usd": 10}` or `{"usd": null}` (no limit).
//! - In a family, the owner's amount holds in every space, and only the owner is asked: for
//!   anyone else the run ends with what it found.
//! - The daily limit is apart from this. exeat holds it whatever is answered here.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::engine::{lock, ApiError, Engine, StageCallUsage};
use crate::paths::Paths;
use crate::settings;
use crate::util::new_id;

pub const STANDARD_USD: f64 = 5.0;
pub const MIN_USD: f64 = 0.5;
pub const MAX_USD: f64 = 1_000.0;
/// Tokens that count as a dollar on a model whose price isn't known. Most such models cost
/// less, some a few times more.
const TOKENS_PER_USD: f64 = 600_000.0;
/// How long a held run waits for an answer. Waiting costs nothing.
pub const WAIT: Duration = Duration::from_secs(30 * 60);

const KEY: &str = "request_limit_usd";

/// What one run has used, and how much it may.
#[derive(Debug, Clone)]
pub struct RunSpend {
    usd: f64,
    /// About what the next call will cost, going by the last ones.
    next: f64,
    /// Some of it was on a model whose price isn't known.
    guessed: bool,
    limit: Option<f64>,
}

impl RunSpend {
    fn new(limit: Option<f64>) -> Self {
        Self {
            usd: 0.0,
            next: 0.0,
            guessed: false,
            limit,
        }
    }

    fn add(&mut self, model: &str, input: u64, output: u64, cost: Option<f64>) {
        let known = cost.or_else(|| crate::usage::estimate_cost_usd(model, input, output));
        self.guessed |= known.is_none();
        let usd = known.unwrap_or((input + output) as f64 / TOKENS_PER_USD);
        self.usd += usd;
        self.next = usd.max(self.next / 2.0);
    }

    /// One more call and a closing answer would go past the amount.
    fn near(&self) -> bool {
        self.limit
            .is_some_and(|l| self.usd > 0.0 && self.usd + self.next * 2.0 >= l)
    }
}

/// What the person said to a held run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Answer {
    Add,
    Remove,
    /// A new total for this request.
    Total(f64),
    Finish,
}

/// Reads an answer: a button's words, or an amount someone typed.
pub fn parse(text: &str) -> Option<Answer> {
    let t = text.trim().trim_end_matches('.').to_lowercase();
    let first = t.split_whitespace().next().unwrap_or("");
    match first {
        "add" | "yes" | "continue" => return Some(Answer::Add),
        "remove" => return Some(Answer::Remove),
        "finish" | "stop" | "no" => return Some(Answer::Finish),
        _ => {}
    }
    let n: f64 = t
        .trim_start_matches('$')
        .trim()
        .replace(',', "")
        .parse()
        .ok()?;
    (n.is_finite() && (MIN_USD..=MAX_USD).contains(&n)).then_some(Answer::Total(n))
}

/// "$5", "$4.60".
pub fn dollars(usd: f64) -> String {
    let cents = (usd * 100.0).round() as i64;
    if cents % 100 == 0 {
        format!("${}", cents / 100)
    } else {
        format!("${}.{:02}", cents / 100, cents % 100)
    }
}

/// Whether an answer fits the question it's for: a new total has to be more than was used.
pub fn check_answer(spend: &Value, text: &str) -> Result<(), String> {
    let used = spend["used_usd"].as_f64().unwrap_or(0.0);
    match parse(text) {
        None => Err(format!(
            "Choose an amount between {} and {}.",
            dollars(MIN_USD),
            dollars(MAX_USD)
        )),
        Some(Answer::Total(n)) if n <= used => Err(format!(
            "This request has already used about {}. Choose more than that.",
            dollars(used)
        )),
        Some(_) => Ok(()),
    }
}

fn stored(settings_json: &Path) -> Option<f64> {
    let v: Value = std::fs::read(settings_json)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    match &v[KEY] {
        Value::Bool(false) => None,
        n => Some(
            n.as_f64()
                .filter(|n| n.is_finite())
                .map_or(STANDARD_USD, |n| n.clamp(MIN_USD, MAX_USD)),
        ),
    }
}

/// The amount in force here: the owner's, in every space. `None`: no limit.
pub fn in_force(paths: &Paths) -> Option<f64> {
    let owner = std::env::var_os(crate::spaces::OWNER_CONFIG_ENV)
        .filter(|_| !is_owner())
        .and_then(|c| Path::new(&c).parent().map(|d| d.join("settings.json")));
    stored(&owner.unwrap_or_else(|| settings::settings_path(paths)))
}

fn is_owner() -> bool {
    crate::spaces::this_person() == crate::people::OWNER
}

/// `request_limit` in `GET /v1/usage`.
pub fn view(paths: &Paths) -> Value {
    json!({
        "usd": in_force(paths), "standard_usd": STANDARD_USD,
        "min_usd": MIN_USD, "max_usd": MAX_USD,
    })
}

impl Engine {
    /// `PUT /v1/usage/request-limit`: the amount for every request from now on.
    pub async fn set_request_limit(&self, usd: Option<f64>) -> Result<Value, ApiError> {
        if !is_owner() {
            return Err(ApiError(
                403,
                "Only the person who set up Kip can change this.".into(),
            ));
        }
        let value = match usd {
            None => json!(false),
            Some(n) if n.is_finite() && (MIN_USD..=MAX_USD).contains(&n) => json!(n),
            Some(_) => {
                return Err(ApiError(
                    400,
                    format!(
                        "Choose an amount between {} and {}.",
                        dollars(MIN_USD),
                        dollars(MAX_USD)
                    ),
                ))
            }
        };
        settings::write_value(&self.paths, KEY, Some(value)).map_err(|e| {
            eprintln!("planloopd: {e}");
            ApiError(500, "That amount couldn't be saved.".into())
        })?;
        // Saved, whether or not today's use can be read right now.
        let usage = self
            .usage()
            .await
            .unwrap_or_else(|_| json!({"available": false, "request_limit": view(&self.paths)}));
        self.emit("", "", json!({"type": "usage", "usage": usage}));
        Ok(usage)
    }

    /// Counts a finished model call of a run, when it's one that costs.
    pub(crate) fn count_spend(&self, run: &str, call: &StageCallUsage) {
        if call.egress.is_none() {
            return;
        }
        lock(&self.run_spend)
            .entry(run.to_string())
            .or_insert_with(|| RunSpend::new(in_force(&self.paths)))
            .add(
                &call.model,
                call.input_tokens,
                call.output_tokens,
                call.cost_usd,
            );
    }

    /// Before a run's next model call: true to go on. Near its amount, the run is held here
    /// until the person answers; false when they chose to finish, or nobody answered.
    pub(crate) async fn may_go_on(
        &self,
        conv: &str,
        run: &str,
        cancel: &CancellationToken,
    ) -> bool {
        loop {
            let Some(s) = lock(&self.run_spend).get(run).cloned() else {
                return true;
            };
            let Some(limit) = s.limit.filter(|_| s.near()) else {
                return true;
            };
            if !is_owner() {
                return false;
            }
            let add = in_force(&self.paths).unwrap_or(STANDARD_USD);
            let about = if s.guessed { "roughly" } else { "about" };
            let question = format!(
                "This request has used {about} {} of its {}. Keep going?",
                dollars(s.usd),
                dollars(limit)
            );
            let options = [
                format!("Add {}", dollars(add)),
                "Remove Limit".to_string(),
                "Finish Now".to_string(),
            ];
            // `spend` lets an app draw its own card; one that doesn't know it shows the
            // question with these buttons, and a typed amount works there too.
            let spend = json!({
                "used_usd": (s.usd * 100.0).round() / 100.0, "limit_usd": limit,
                "add_usd": add, "guessed": s.guessed,
                "min_usd": MIN_USD, "max_usd": MAX_USD,
            });
            let (answered, text) = self
                .ask_user_about(
                    conv,
                    run,
                    &new_id("tc_"),
                    &question,
                    &options,
                    Some(("spend", spend)),
                    WAIT,
                    cancel,
                )
                .await;
            if cancel.is_cancelled() {
                return true; // The run ends as cancelled at its next call.
            }
            let new = match answered.then(|| parse(&text)).flatten() {
                Some(Answer::Add) => Some(limit.max(s.usd) + add),
                Some(Answer::Remove) => None,
                Some(Answer::Total(n)) => Some(n),
                Some(Answer::Finish) | None => return false,
            };
            if let Some(s) = lock(&self.run_spend).get_mut(run) {
                s.limit = new;
                // A total just above what was used means a little more, not the same question.
                if new.is_some_and(|n| n > s.usd) && s.near() {
                    s.next = 0.0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_held_before_its_amount_not_after() {
        let mut s = RunSpend::new(Some(5.0));
        assert!(!s.near());
        let mut calls = 0;
        while !s.near() {
            s.add("x/y", 0, 0, Some(0.10));
            calls += 1;
        }
        // Room is left for one more call and the closing answer.
        assert!((48..=49).contains(&calls), "{calls}");
        s.limit = Some(10.0);
        assert!(!s.near());
        s.limit = None;
        assert!(!s.near());

        // Without a known price, tokens stand in: 3M are $5.
        let mut s = RunSpend::new(Some(5.0));
        s.add("x/y", 3_000_000, 0, None);
        assert!(s.near() && s.guessed);
        assert_eq!(dollars(s.usd), "$5");
    }

    #[test]
    fn answers_are_buttons_or_an_amount() {
        assert_eq!(parse("Add $5"), Some(Answer::Add));
        assert_eq!(parse("Remove Limit"), Some(Answer::Remove));
        assert_eq!(parse("Finish Now"), Some(Answer::Finish));
        assert_eq!(parse("$1,000"), Some(Answer::Total(1000.0)));
        assert_eq!(parse("12.50"), Some(Answer::Total(12.5)));
        for bad in ["", "lots", "0", "-3", "nan", "99999"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        let spend = json!({"used_usd": 4.6});
        assert!(check_answer(&spend, "4").unwrap_err().contains("$4.60"));
        assert!(check_answer(&spend, "8").is_ok());
        assert!(check_answer(&spend, "hm").is_err());
    }

    #[test]
    fn the_amount_is_five_dollars_until_set_and_can_be_off() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("settings.json");
        assert_eq!(stored(&f), Some(5.0));
        for (text, want) in [
            ("{\"request_limit_usd\": 12.5}", Some(12.5)),
            ("{\"request_limit_usd\": false}", None),
            ("{\"request_limit_usd\": \"x\"}", Some(5.0)),
        ] {
            std::fs::write(&f, text).unwrap();
            assert_eq!(stored(&f), want);
        }
    }
}
