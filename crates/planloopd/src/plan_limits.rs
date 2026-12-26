//! When a person's own plan reaches its limit (shipyard-media/kip#137).
//!
//! Kip carries on and says so once, where it happened. In order, whoever can take the job:
//!
//! 1. another plan of the same person's
//! 2. for a job that was handed to the plan, the chat's own model: it would have answered anyway,
//!    and one that is free stays free
//! 3. for a chat that is on the plan itself, a model behind a saved key (the owner's key, for a
//!    family member too), or with no key a local model that runs
//!
//! With none of these the run ends, and an app offers to do it when the plan is ready again. The
//! daily limit and the pause of a long request count what a key pays for, as they always do.
//! Until the plan is ready again it gets no jobs, so nothing waits for it to refuse.
//!
//! A sign-in that ended is something else: it needs the person. A job handed to such a plan is
//! answered by the chat's model, and a chat on it stops and asks for the sign-in.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use jiff::{tz::TimeZone, SignedDuration, Timestamp, Zoned};
use regex::{Captures, Regex};
use serde_json::{json, Value};

use crate::config::{self, Config, Resolved};
use crate::engine::{read_trace, ApiError, Engine};
use crate::model::ModelError;
use crate::right_model::{self, Need};
use crate::steer::ActiveBackend;
use crate::{schedule, settings};

/// In a person's `settings.json`: `{"claude": {"since": …, "until": …}}`.
const LIMITED: &str = "plans_limited";
/// How long a plan rests when its tool doesn't say when it's ready again.
const UNKNOWN_REST_SECS: i64 = 60 * 60;
/// A time further away than this was misread.
const LONGEST: SignedDuration = SignedDuration::from_hours(24 * 32);
/// Trace and event: a plan was at its limit in this run.
pub const EVENT: &str = "plans.at_limit";

/// Whether a failed run's error says that the plan has reached its own limit.
pub(crate) fn at_its_limit(error: &str) -> bool {
    let l = error.to_ascii_lowercase();
    [
        "usage limit",
        "hit your limit",
        "limit reached",
        "rate limit",
        "too many requests",
        "quota",
        "error 429",
        "status 429",
    ]
    .iter()
    .any(|w| l.contains(w))
}

/// When the plan is ready again, when its tool said so in words this knows: a Unix time after
/// `|`, "resets 5pm (America/Los_Angeles)", "resets Dec 26, 5pm", "try again at 5:30 PM", or
/// "in 2 hours 5 minutes". `now` is in the person's own time zone. Anything else is `None`: Kip
/// then says no time rather than a wrong one.
pub(crate) fn ready_again(error: &str, now: &Zoned) -> Option<Timestamp> {
    static UNIX: OnceLock<Regex> = OnceLock::new();
    static IN: OnceLock<Regex> = OnceLock::new();
    static AT: OnceLock<Regex> = OnceLock::new();
    let re = |cell: &'static OnceLock<Regex>, s: &str| cell.get_or_init(|| Regex::new(s).unwrap());
    let number = |c: &Captures, n: &str| c.name(n).and_then(|m| m.as_str().parse::<i64>().ok());

    let at = if let Some(c) = re(&UNIX, r"\|(\d{10})\b").captures(error) {
        Timestamp::from_second(c[1].parse().ok()?).ok()?
    } else if let Some(c) = re(
        &IN,
        r"(?i)(?:resets?|try again|again) in (?:(?P<d>\d+) ?d(?:ays?)?)?,? ?(?:(?P<h>\d+) ?h(?:(?:ou)?rs?)?)?,? ?(?:(?P<m>\d+) ?m(?:in(?:ute)?s?)?)?",
    )
    .captures(error)
    {
        let part = |n| number(&c, n).unwrap_or(0);
        let minutes = (part("d") * 24 + part("h")) * 60 + part("m");
        if minutes == 0 {
            return None;
        }
        now.timestamp()
            .checked_add(SignedDuration::from_mins(minutes))
            .ok()?
    } else {
        let c = re(
            &AT,
            r"(?i)(?:resets?|try again|again)(?: (?:at|on))? (?:(?P<month>jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]* (?P<day>\d{1,2})(?:,| at|, at)? )?(?P<h>\d{1,2})(?::(?P<m>\d{2}))? ?(?P<half>[ap])\.?m\b\.?(?: \((?P<zone>[A-Za-z_]+/[A-Za-z_/]+|UTC)\))?",
        )
        .captures(error)?;
        let hour = number(&c, "h").filter(|h| (1..=12).contains(h))? % 12
            + if c["half"].eq_ignore_ascii_case("p") { 12 } else { 0 };
        let zone = match c.name("zone") {
            Some(z) => TimeZone::get(z.as_str()).ok()?,
            None => now.time_zone().clone(),
        };
        let here = now.with_time_zone(zone);
        let mut then = here
            .with()
            .hour(hour as i8)
            .minute(number(&c, "m").unwrap_or(0) as i8)
            .second(0)
            .subsec_nanosecond(0);
        if let (Some(month), Some(day)) = (c.name("month"), number(&c, "day")) {
            let names = "janfebmaraprmayjunjulaugsepoctnovdec";
            let month = names.find(&month.as_str().to_ascii_lowercase())? / 3 + 1;
            then = then.month(month as i8).day(day as i8);
        }
        let then = then.build().ok()?;
        if then > here {
            then.timestamp()
        } else if c.name("month").is_some() {
            // January, said in December.
            then.checked_add(jiff::Span::new().years(1)).ok()?.timestamp()
        } else {
            then.checked_add(jiff::Span::new().days(1)).ok()?.timestamp()
        }
    };
    let away = at.duration_since(now.timestamp());
    (away > SignedDuration::ZERO && away < LONGEST).then_some(at)
}

impl Engine {
    /// The plans resting at their limit, and when each is ready again if its tool said.
    pub(crate) fn limited_plans(&self) -> BTreeMap<String, Option<Timestamp>> {
        let now = Timestamp::now();
        let all = settings::read_value(&self.paths, LIMITED);
        all.as_object()
            .into_iter()
            .flatten()
            .filter_map(|(plan, v)| {
                let time = |k: &str| v[k].as_str().and_then(|t| t.parse::<Timestamp>().ok());
                let until = time("until");
                let rests = match until {
                    Some(t) => t > now,
                    None => now.as_second() - time("since")?.as_second() < UNKNOWN_REST_SECS,
                };
                rests.then(|| (plan.clone(), until))
            })
            .collect()
    }

    fn set_limited(&self, plan: &str, until: Option<Option<Timestamp>>) {
        let mut all = settings::read_value(&self.paths, LIMITED);
        match until {
            None if all.get(plan).is_none() => return,
            None => {
                all.as_object_mut().map(|o| o.remove(plan));
            }
            Some(until) => {
                if !all.is_object() {
                    all = json!({});
                }
                all[plan] = json!({
                    "since": Timestamp::now().to_string(),
                    "until": until.map(|t| t.to_string()),
                });
            }
        }
        let value = all
            .as_object()
            .is_some_and(|o| !o.is_empty())
            .then_some(all);
        if let Err(e) = settings::write_value(&self.paths, LIMITED, value) {
            eprintln!("planloopd: couldn't note {plan}'s limit: {e}");
        }
    }

    /// Who answers in the place of the plan at the front of `chain`, best first. `job` is what
    /// the chat's own model handed to it; `None` when the chat is on the plan itself. Empty when
    /// nobody can.
    async fn in_its_place(
        self: &Arc<Self>,
        cfg: &Config,
        chain: &[Resolved],
        job: Option<Need>,
    ) -> Vec<Resolved> {
        let mut out = Vec::new();
        for alias in self.own_plans(cfg).await {
            let Some((agent, _)) = config::parse_subscription_model_alias(&alias) else {
                continue;
            };
            if chain[0].subscription_agent.as_deref() == Some(agent)
                || !right_model::plan_suits(job.unwrap_or(Need::Hard), &alias)
            {
                continue;
            }
            let bare = format!("agent/{agent}");
            let known = [agent.to_string()];
            if let Ok(r) = cfg.resolve_with_agents(Some(&bare), &[], &known) {
                out.extend(r);
            }
        }
        out.extend(chain[1..].iter().cloned());
        if job.is_none() && !out.iter().any(|r| r.subscription_agent.is_none()) {
            let egress = self.live_egress_providers().await;
            if let Some(alias) = self.model_without_a_plan(cfg, &egress).await {
                if let Ok(r) = cfg.resolve(Some(&alias), &egress) {
                    out.extend(r);
                }
            }
        }
        out
    }

    /// A chat on a plan that is at its limit goes straight to whoever answers in its place. That
    /// was said when it happened. With nobody, the plan is asked again: it may be ready early.
    pub(crate) async fn past_a_limited_plan(
        self: &Arc<Self>,
        cfg: &Config,
        chain: Vec<Resolved>,
    ) -> Vec<Resolved> {
        let resting = match &chain[0].subscription_agent {
            Some(plan) => self.limited_plans().contains_key(plan),
            None => false,
        };
        if !resting {
            return chain;
        }
        let others = self.in_its_place(cfg, &chain, None).await;
        if others.is_empty() {
            chain
        } else {
            others
        }
    }

    /// After a run on the plan at the front of `chain`: notes how the plan is, and when it
    /// couldn't do the job and hadn't started on it, puts whoever answers in its place at the
    /// front and says so. False when this run is over.
    pub(crate) async fn carry_on(
        self: &Arc<Self>,
        cfg: Option<&Config>,
        conv: &str,
        run: &str,
        chain: &mut Vec<Resolved>,
        outcome: &Result<(String, String), ModelError>,
    ) -> bool {
        let Some(plan) = chain[0].subscription_agent.clone() else {
            return false;
        };
        let error = match outcome {
            Ok(_) => {
                self.set_limited(&plan, None);
                let _ = self.set_ended(&plan, false);
                return false;
            }
            Err(ModelError::Cancelled | ModelError::CapReached { .. }) => return false,
            Err(e) => e.to_string(),
        };
        let signed_out = crate::tools::is_sign_in_refusal(&error);
        let limited = !signed_out && at_its_limit(&error);
        let mut until = None;
        if signed_out {
            let _ = self.set_ended(&plan, true);
        } else if limited {
            let zone = schedule::zone(&self.time_zone_for(conv)).unwrap_or_else(TimeZone::system);
            until = ready_again(&error, &Zoned::now().with_time_zone(zone));
            self.set_limited(&plan, Some(until));
        }
        let trace = read_trace(&self.paths, conv);
        let mine = |e: &&Value| e["run"] == run;
        let job = trace
            .iter()
            .filter(mine)
            .find(|e| e["type"] == right_model::HANDOVER_EVENT && e["state"].is_null())
            .map(|e| Need::of_handover(&e["why"]));
        let started = trace.iter().filter(mine).any(|e| {
            matches!(
                e["type"].as_str(),
                Some("tool.call" | crate::run_steps::TOOL_EVENT)
            )
        });
        let next = match cfg {
            Some(cfg) if limited => self.in_its_place(cfg, chain, job).await,
            _ if job.is_some() => chain[1..].to_vec(),
            _ => Vec::new(),
        };
        let goes_on = !started && !next.is_empty();
        if limited {
            self.say_at_limit(conv, run, &plan, until, next.first(), goes_on);
        }
        if !goes_on {
            return false;
        }
        let to = next[0].alias.clone();
        eprintln!(
            "planloopd: {} couldn't take {run} ({}), so {to} answers",
            chain[0].alias,
            planloop_contract::redact_secrets(&error)
        );
        if signed_out {
            // Said once, where it happened: this answer comes without the plan.
            self.emit(
                conv,
                run,
                json!({"type": "plans.sign_in_ended", "conv": conv, "run": run, "plan": plan}),
            );
        }
        let to_a_plan = next[0].subscription_agent.is_some();
        let _ = self.append(
            conv,
            run,
            right_model::HANDOVER_EVENT,
            if to_a_plan {
                json!({"state": "moved", "from": chain[0].alias, "to": to})
            } else {
                json!({"state": "returned", "to": to})
            },
        );
        if !to_a_plan {
            self.set_active_backend(conv, run, ActiveBackend::DirectToolLoop);
        }
        self.run_moved_to(conv, run, &to);
        *chain = next;
        true
    }

    /// Tells the apps, and the conversation for when it's opened again. `answers_with` is
    /// `key` (with the service's `provider_name`) or `mac`, and null when another plan took it
    /// or nobody can. `stopped`: the run ends here.
    fn say_at_limit(
        &self,
        conv: &str,
        run: &str,
        plan: &str,
        until: Option<Timestamp>,
        next: Option<&Resolved>,
        goes_on: bool,
    ) {
        let next = next.filter(|n| n.subscription_agent.is_none());
        let fields = json!({
            "plan": plan,
            "until": until.map(|t| t.to_string()),
            "answers_with": next.map(|n| if n.egress.is_some() { "key" } else { "mac" }),
            "provider_name": next.and_then(|n| n.egress.as_deref()).map(settings::service_name),
            "stopped": !goes_on,
        });
        let _ = self.append(conv, run, EVENT, fields.clone());
        let mut event = json!({"type": EVENT, "conv": conv, "run": run});
        for (k, v) in fields.as_object().into_iter().flatten() {
            event[k] = v.clone();
        }
        self.emit(conv, run, event);
    }

    /// `POST /v1/plans/{id}/later` `{"conv": "…", "run": "…"}`: does a request that stopped at
    /// this plan's limit when the plan is ready again, as a scheduled task in its conversation.
    pub fn do_it_later(&self, id: &str, body: &Value) -> Result<Value, ApiError> {
        let (conv, run) = (
            body["conv"].as_str().unwrap_or(""),
            body["run"].as_str().unwrap_or(""),
        );
        if !self.has_conversation(conv) {
            return Err(ApiError::new(404, format!("unknown conversation {conv}")));
        }
        let Some(Some(until)) = self.limited_plans().get(id).copied() else {
            return Err(ApiError::new(
                409,
                "That plan can be used now, or it didn't say when it's ready. Send your message again.",
            ));
        };
        let text = read_trace(&self.paths, conv)
            .iter()
            .find(|e| e["run"] == run && e["type"] == "message" && e["role"] == "user")
            .and_then(|e| e["content"].as_str().map(str::to_string))
            .ok_or_else(|| ApiError::new(404, format!("no request in run {run}")))?;
        if text.chars().count() > schedule::MAX_TASK {
            return Err(ApiError::new(
                413,
                "That message is too long to do later by itself. Send it again when the plan is ready.",
            ));
        }
        let zone_name = self.time_zone_for(conv);
        let zone = schedule::zone(&zone_name).unwrap_or_else(TimeZone::system);
        // A minute after, so the service's clock agrees.
        let at = until
            .checked_add(SignedDuration::from_mins(1))
            .map_err(|e| ApiError::new(500, e.to_string()))?;
        let request = schedule::Request {
            kind: schedule::Kind::Task,
            text,
            start: at.to_zoned(zone).datetime(),
            repeat: None,
            instant: Some(at),
        };
        let item = self
            .add_scheduled(conv, run, request, &zone_name)
            .map_err(|e| ApiError::new(409, e))?;
        Ok(json!({"item": item}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_when_a_plan_is_ready_again_or_says_nothing() {
        let now: Zoned = "2026-12-24T13:20:00-08:00[America/Los_Angeles]"
            .parse()
            .unwrap();
        for (said, at) in [
            (
                "Claude AI usage limit reached|1798160400",
                Some("2026-12-25T01:00:00Z"),
            ),
            (
                "You've hit your limit · resets 5pm (America/Los_Angeles)",
                Some("2026-12-25T01:00:00Z"),
            ),
            (
                "You've hit your limit · resets 5pm (America/New_York)",
                Some("2026-12-24T22:00:00Z"),
            ),
            (
                "5-hour limit reached ∙ resets 11:30am",
                Some("2026-12-25T19:30:00Z"),
            ),
            (
                "Limit reached, resets Dec 26, 5pm",
                Some("2026-12-27T01:00:00Z"),
            ),
            (
                "Weekly limit reached, resets Jan 2 at 9am",
                Some("2027-01-02T17:00:00Z"),
            ),
            (
                "usage limit. Try again at 5:30 PM.",
                Some("2026-12-25T01:30:00Z"),
            ),
            (
                "usage limit. Try again in 1 day 2 hours 5 minutes.",
                Some("2026-12-25T23:25:00Z"),
            ),
            (
                "usage limit reached, resets in 45m",
                Some("2026-12-24T22:05:00Z"),
            ),
            ("usage limit reached", None),
            ("usage limit reached. Try again later.", None),
            ("usage limit reached. Resets in a while", None),
            ("resets 25pm", None),
            // Long gone, and too far to be true.
            ("usage limit reached|1600000000", None),
            ("usage limit reached|1998160400", None),
        ] {
            let at = at.map(|t| t.parse::<Timestamp>().unwrap());
            assert_eq!(ready_again(said, &now), at, "{said}");
        }
    }

    #[test]
    fn a_limit_is_not_a_sign_in_or_a_crash() {
        assert!(at_its_limit(
            "Claude Code exited with code 1: You've hit your limit"
        ));
        assert!(at_its_limit("Error: usage limit reached"));
        assert!(!at_its_limit(&crate::tools::subscription_sign_in_words(
            "claude"
        )));
        assert!(!at_its_limit("Codex exited with code 1: boom"));
    }
}
