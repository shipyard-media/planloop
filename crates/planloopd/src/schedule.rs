//! The clock: reminders and scheduled tasks.
//!
//! The agent sets them with `schedule.add` (one time or repeating, in the person's time
//! zone), lists them with `schedule.list` and cancels them with `schedule.cancel`; the apps
//! list and cancel them with `GET /v1/schedule` and `DELETE /v1/schedule/{id}`, and answer one
//! that went off with `POST /v1/schedule/{id}/done` or `/later` (`{"minutes": 10}`). They are kept
//! in `<home>/schedule.json` and fired by planloopd itself, so they go off whether or not an
//! app is open:
//!
//! - a **reminder** is written into its conversation (a `reminder` event in a short run of its
//!   own, no model call) and sent to the apps as a `reminder` event;
//! - a **task** posts its saved request into its conversation as a new message, in the voice
//!   of the app that set it, and the agent works on it like any other request.
//!
//! The apps also get every upcoming time (`upcoming`), so a phone can put a notification on
//! its own clock and ring even while it can't reach the Mac. When the Mac was asleep or off at
//! the time, a reminder goes off as soon as planloopd is back (marked late); a task more than
//! an hour late is skipped with a note, and a repeating one carries on from its next time.

use std::path::PathBuf;
use std::sync::Mutex;

use jiff::civil::{DateTime, Weekday};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan, Zoned};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::util::{atomic_write, new_id, now_ts};

pub const SCHEDULE_ADD: &str = "schedule.add";
pub const SCHEDULE_LIST: &str = "schedule.list";
pub const SCHEDULE_CANCEL: &str = "schedule.cancel";

/// At most this many reminders and tasks wait at once.
pub const MAX_ACTIVE: usize = 200;
/// How many upcoming times the apps get for a repeating one (a phone schedules that many).
pub const UPCOMING: usize = 8;
/// A reminder's words, and a task's request.
pub const MAX_REMINDER: usize = 500;
pub const MAX_TASK: usize = 4000;
/// How far out one may be set: about ten years.
const MAX_MINUTES: i64 = 10 * 366 * 24 * 60;
/// A task later than this (the Mac was asleep) is skipped instead of run.
pub const TASK_GRACE_SECS: i64 = 60 * 60;
/// A task whose conversation is busy waits this long between tries, and gives up after
/// `TASK_GRACE_SECS`.
pub const BUSY_RETRY_SECS: i64 = 60;
/// Finished and cancelled ones stay listed this long, so a card can say what became of them.
const KEEP_FINISHED_SECS: i64 = 7 * 24 * 60 * 60;
/// Guards the occurrence scans.
const SCAN_LIMIT: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Reminder,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Every {
    Hour,
    Day,
    Weekday,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repeat {
    pub every: Every,
    #[serde(default = "one")]
    pub interval: u32,
    /// For `week`: the days, `mon`…`sun`. Empty: the start's own day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<String>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub conv: String,
    pub kind: Kind,
    pub text: String,
    /// IANA name, such as `America/Los_Angeles`.
    pub time_zone: String,
    /// The first time, on the wall clock of `time_zone` (`2026-12-18T13:40:00`).
    pub start: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<Repeat>,
    /// When it goes off next (RFC 3339 with offset). None once finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// `active`, `done` or `cancelled`.
    pub state: String,
    pub created: String,
    /// When it last changed state (done, cancelled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// The app that set it (`kip`): a task runs in that app's voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default)]
    pub fired: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired: Option<String>,
    /// A task whose conversation was busy: not before this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_until: Option<String>,
    /// Set with `in_minutes`: the exact instant it starts (RFC 3339). Its wall-clock `start`
    /// alone can't tell the two 1:30 AMs apart when daylight saving ends, so the first
    /// occurrence is this instant, not the earlier of the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instant: Option<String>,
    /// A reminder that went off and that nobody has marked as done or moved yet: since when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rang: Option<String>,
    /// When the person marked its last ring as done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
}

impl Item {
    pub fn is_active(&self) -> bool {
        self.state == "active"
    }

    fn tz(&self) -> TimeZone {
        zone(&self.time_zone).unwrap_or_else(TimeZone::system)
    }

    fn start_dt(&self) -> Option<DateTime> {
        self.start.parse::<DateTime>().ok()
    }

    /// The first time strictly after `after`, or None when there is none (a one-time one that
    /// has passed).
    pub fn next_after(&self, after: Timestamp) -> Option<Zoned> {
        let start = self.start_dt()?;
        // Set with `in_minutes`: until its exact start has passed, that is the next time
        // (when the start is one of its occurrences).
        let instant = self
            .instant
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok());
        if let Some(t) = instant {
            // An hourly repeat set with `in_minutes` counts its hours from the exact start,
            // so every `interval` hours after it, whichever side of a repeated hour it is.
            if let Some(r) = self.repeat.as_ref().filter(|r| r.every == Every::Hour) {
                if t > after {
                    return Some(t.to_zoned(self.tz()));
                }
                let step = i64::from(r.interval.max(1)) * 3600;
                let gone = after.as_second() - t.as_second();
                let k = gone / step + 1;
                let next = Timestamp::from_second(t.as_second() + k * step).ok()?;
                return Some(next.to_zoned(self.tz()));
            }
            if t > after && starts_on_an_occurrence(start, self.repeat.as_ref()) {
                return Some(t.to_zoned(self.tz()));
            }
        }
        next_after(start, &self.tz(), self.repeat.as_ref(), after)
    }

    /// Its next few times from `now` on: the next one, and for a repeating one the ones after.
    pub fn upcoming(&self, n: usize) -> Vec<Zoned> {
        let mut out = Vec::new();
        let Some(first) = self
            .next
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok())
        else {
            return out;
        };
        let tz = self.tz();
        out.push(first.to_zoned(tz.clone()));
        if self.repeat.is_some() {
            let mut t = first;
            while out.len() < n {
                match self.next_after(t) {
                    Some(z) => {
                        t = z.timestamp();
                        out.push(z);
                    }
                    None => break,
                }
            }
        }
        out
    }

    /// What the apps get: the item, with its times in plain words and as timestamps.
    pub fn view(&self) -> Value {
        let now = Zoned::now().with_time_zone(self.tz());
        let upcoming: Vec<String> = self.upcoming(UPCOMING).iter().map(rfc3339).collect();
        let next = self
            .next
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok())
            .map(|t| t.to_zoned(self.tz()));
        let mut v = json!({
            "id": self.id,
            "conv": self.conv,
            "kind": self.kind,
            "text": self.text,
            "state": self.state,
            "time_zone": self.time_zone,
            "created": self.created,
            "upcoming": upcoming,
        });
        if let Some(n) = &next {
            v["next"] = json!(rfc3339(n));
            v["when"] = json!(capitalized(&when_words(n, &now)));
        }
        if let Some(r) = &self.repeat {
            if let Some(start) = self.start_dt() {
                v["repeat"] = json!(r);
                v["repeats"] = json!(capitalized(&repeat_words(r, start)));
            }
        }
        if let Some(e) = &self.ended {
            v["ended"] = json!(e);
        }
        if let Some(l) = &self.last_fired {
            v["last_fired"] = json!(l);
        }
        if let Some(r) = &self.rang {
            v["rang"] = json!(r);
        }
        if let Some(c) = &self.checked {
            v["checked"] = json!(c);
        }
        v
    }

    /// One line for the agent: kind, words, when, and its id.
    pub fn line(&self) -> String {
        let now = Zoned::now().with_time_zone(self.tz());
        let when = match (&self.repeat, self.start_dt()) {
            (Some(r), Some(start)) => {
                let next = self
                    .next
                    .as_deref()
                    .and_then(|t| t.parse::<Timestamp>().ok())
                    .map(|t| when_words(&t.to_zoned(self.tz()), &now))
                    .unwrap_or_default();
                format!("{}; next {next}", repeat_words(r, start))
            }
            _ => self
                .next
                .as_deref()
                .and_then(|t| t.parse::<Timestamp>().ok())
                .map(|t| when_words(&t.to_zoned(self.tz()), &now))
                .unwrap_or_else(|| "finished".into()),
        };
        let kind = match self.kind {
            Kind::Reminder => "reminder",
            Kind::Task => "task",
        };
        format!("- {kind} \"{}\": {when} (id {})", self.text, self.id)
    }
}

pub fn zone(name: &str) -> Option<TimeZone> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    TimeZone::get(name).ok()
}

/// The Mac's own time zone, by IANA name when it has one.
pub fn system_zone_name() -> String {
    TimeZone::system()
        .iana_name()
        .map(str::to_string)
        .unwrap_or_else(|| "UTC".into())
}

fn rfc3339(z: &Zoned) -> String {
    z.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn weekday_of(s: &str) -> Option<Weekday> {
    match s.trim().to_ascii_lowercase().get(..3)? {
        "mon" => Some(Weekday::Monday),
        "tue" => Some(Weekday::Tuesday),
        "wed" => Some(Weekday::Wednesday),
        "thu" => Some(Weekday::Thursday),
        "fri" => Some(Weekday::Friday),
        "sat" => Some(Weekday::Saturday),
        "sun" => Some(Weekday::Sunday),
        _ => None,
    }
}

fn weekday_name(d: Weekday) -> &'static str {
    match d {
        Weekday::Monday => "Monday",
        Weekday::Tuesday => "Tuesday",
        Weekday::Wednesday => "Wednesday",
        Weekday::Thursday => "Thursday",
        Weekday::Friday => "Friday",
        Weekday::Saturday => "Saturday",
        Weekday::Sunday => "Sunday",
    }
}

fn clock(z: &Zoned) -> String {
    z.strftime("%-I:%M %p").to_string()
}

fn clock_dt(d: DateTime) -> String {
    d.strftime("%-I:%M %p").to_string()
}

fn ordinal(n: i8) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// "today at 1:40 PM", "tomorrow at 9:00 AM", "Monday at 9:00 AM", "December 30 at 9:00 AM".
pub fn when_words(z: &Zoned, now: &Zoned) -> String {
    let days = (z.date() - now.date()).get_days();
    let at = clock(z);
    match days {
        0 => format!("today at {at}"),
        1 => format!("tomorrow at {at}"),
        2..=6 => format!("{} at {at}", weekday_name(z.weekday())),
        _ if z.year() == now.year() => format!("{} at {at}", z.strftime("%B %-d")),
        _ => format!("{} at {at}", z.strftime("%B %-d, %Y")),
    }
}

/// "every day at 9:00 AM", "every weekday at 8:30 AM", "every Monday and Thursday at 6:00 PM",
/// "every 2 hours", "every month on the 5th at 9:00 AM".
pub fn repeat_words(r: &Repeat, start: DateTime) -> String {
    let n = r.interval.max(1);
    let at = clock_dt(start);
    let every = |one: &str, many: &str| {
        if n == 1 {
            format!("every {one}")
        } else {
            format!("every {n} {many}")
        }
    };
    match r.every {
        Every::Hour => every("hour", "hours"),
        Every::Day => format!("{} at {at}", every("day", "days")),
        Every::Weekday => format!("every weekday at {at}"),
        Every::Week => {
            let days = week_days(r, start);
            let names: Vec<&str> = days.iter().map(|d| weekday_name(*d)).collect();
            let list = match names.len() {
                0 | 1 => names.first().copied().unwrap_or("").to_string(),
                _ => format!(
                    "{} and {}",
                    names[..names.len() - 1].join(", "),
                    names[names.len() - 1]
                ),
            };
            if n == 1 {
                format!("every {list} at {at}")
            } else {
                format!("every {n} weeks on {list} at {at}")
            }
        }
        Every::Month => format!(
            "{} on the {} at {at}",
            every("month", "months"),
            ordinal(start.day())
        ),
        Every::Year => format!(
            "{} on {} at {at}",
            every("year", "years"),
            start.strftime("%B %-d")
        ),
    }
}

fn week_days(r: &Repeat, start: DateTime) -> Vec<Weekday> {
    let mut days: Vec<Weekday> = r.days.iter().filter_map(|d| weekday_of(d)).collect();
    if days.is_empty() {
        days.push(start.weekday());
    }
    days.sort_by_key(|d| d.to_monday_one_offset());
    days.dedup();
    days
}

/// The wall-clock time `dt` in `tz`. A time that doesn't exist (a spring-forward gap) moves
/// later; a time that happens twice is the first.
fn at_zone(dt: DateTime, tz: &TimeZone) -> Option<Zoned> {
    dt.to_zoned(tz.clone()).ok()
}

/// The first occurrence strictly after `after`.
pub fn next_after(
    start: DateTime,
    tz: &TimeZone,
    repeat: Option<&Repeat>,
    after: Timestamp,
) -> Option<Zoned> {
    let first = at_zone(start, tz)?;
    let Some(r) = repeat else {
        return (first.timestamp() > after).then_some(first);
    };
    let n = i64::from(r.interval.max(1));
    match r.every {
        Every::Hour => {
            if first.timestamp() > after {
                return Some(first);
            }
            let step = n * 3600;
            let gone = after.as_second() - first.timestamp().as_second();
            let k = gone / step + 1;
            let t = Timestamp::from_second(first.timestamp().as_second() + k * step).ok()?;
            Some(t.to_zoned(tz.clone()))
        }
        Every::Day | Every::Month | Every::Year => {
            // Estimate how many periods have gone by, then step from a little before. The
            // estimate must never land past the answer, so months and years are counted on
            // the calendar: dividing elapsed days by 28 runs ahead of real months.
            let after_date = after.to_zoned(tz.clone()).date();
            let first_k = match r.every {
                Every::Month => {
                    let months = (i64::from(after_date.year()) - i64::from(start.year())) * 12
                        + i64::from(after_date.month())
                        - i64::from(start.month());
                    months.max(0) / n - 1
                }
                Every::Year => {
                    let years = i64::from(after_date.year()) - i64::from(start.year());
                    years.max(0) / n - 1
                }
                _ => {
                    let gone_days = (after.as_second() - first.timestamp().as_second()) / 86_400;
                    gone_days / n - 2
                }
            }
            .max(0);
            for k in (first_k..).take(SCAN_LIMIT) {
                let dt = match r.every {
                    Every::Day => start.checked_add((k * n).days()).ok()?,
                    Every::Month => start.checked_add((k * n).months()).ok()?,
                    _ => start.checked_add((k * n).years()).ok()?,
                };
                let z = at_zone(dt, tz)?;
                if z.timestamp() > after {
                    return Some(z);
                }
            }
            None
        }
        Every::Weekday | Every::Week => {
            let days = match r.every {
                Every::Weekday => vec![
                    Weekday::Monday,
                    Weekday::Tuesday,
                    Weekday::Wednesday,
                    Weekday::Thursday,
                    Weekday::Friday,
                ],
                _ => week_days(r, start),
            };
            let interval = if r.every == Every::Week { n } else { 1 };
            // The Monday of the start's week: weeks are counted from it.
            let week0 = start
                .date()
                .checked_sub(i64::from(start.weekday().to_monday_zero_offset()).days())
                .ok()?;
            // Begin at the later of the start and a little before `after`.
            let after_day = after.to_zoned(tz.clone()).date();
            let mut d = if after_day > start.date() {
                after_day.checked_sub(1.day()).ok()?
            } else {
                start.date()
            };
            for _ in 0..SCAN_LIMIT {
                let weeks = (d - week0).get_days() / 7;
                if days.contains(&d.weekday()) && i64::from(weeks) % interval == 0 {
                    let dt = d.to_datetime(start.time());
                    if dt >= start {
                        let z = at_zone(dt, tz)?;
                        if z.timestamp() > after {
                            return Some(z);
                        }
                    }
                }
                d = d.checked_add(1.day()).ok()?;
            }
            None
        }
    }
}

/// Whether `start` itself is one of the repeat's occurrences. Weekly repeats can start on a
/// day that isn't one of their days; the others always start on their first occurrence.
fn starts_on_an_occurrence(start: DateTime, repeat: Option<&Repeat>) -> bool {
    let Some(r) = repeat else {
        return true;
    };
    match r.every {
        Every::Weekday => !matches!(start.weekday(), Weekday::Saturday | Weekday::Sunday),
        Every::Week => week_days(r, start).contains(&start.weekday()),
        _ => true,
    }
}

/// What `schedule.add` was asked for, checked. `now` is the person's own time.
pub struct Request {
    pub kind: Kind,
    pub text: String,
    pub start: DateTime,
    pub repeat: Option<Repeat>,
    /// With `in_minutes`: the exact instant of `start`, which a repeated wall-clock hour
    /// (the end of daylight saving) can't name on its own.
    pub instant: Option<Timestamp>,
}

/// Reads `schedule.add`'s arguments. Errors are written for the model.
pub fn parse_request(args: &Value, now: &Zoned) -> Result<Request, String> {
    let kind = match args["kind"].as_str().map(str::trim) {
        Some("reminder") => Kind::Reminder,
        Some("task") => Kind::Task,
        _ => return Err("`kind` must be \"reminder\" or \"task\".".into()),
    };
    let text = args["text"]
        .as_str()
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    if text.is_empty() {
        return Err("`text` is empty: say what to remind them of, or what to do.".into());
    }
    let max = match kind {
        Kind::Reminder => MAX_REMINDER,
        Kind::Task => MAX_TASK,
    };
    if text.chars().count() > max {
        return Err(format!("`text` is too long (at most {max} characters)."));
    }
    let repeat = match &args["repeat"] {
        Value::Null => None,
        v => {
            let r: Repeat = serde_json::from_value(v.clone()).map_err(|_| {
                "`repeat` must be {\"every\": \"hour\"|\"day\"|\"weekday\"|\"week\"|\"month\"|\"year\", \"interval\"?: number, \"days\"?: [\"mon\", …]}.".to_string()
            })?;
            if r.interval == 0 || r.interval > 1000 {
                return Err("`repeat.interval` must be between 1 and 1000.".into());
            }
            for d in &r.days {
                if weekday_of(d).is_none() {
                    return Err(format!(
                        "`repeat.days` has \"{d}\"; use mon, tue, wed, thu, fri, sat or sun."
                    ));
                }
            }
            if !r.days.is_empty() && r.every != Every::Week {
                return Err("`repeat.days` goes with \"every\": \"week\".".into());
            }
            Some(r)
        }
    };
    let in_minutes = match &args["in_minutes"] {
        Value::Null => None,
        v => Some(
            v.as_f64()
                .filter(|m| *m > 0.0 && *m <= MAX_MINUTES as f64)
                .ok_or("`in_minutes` must be a number of minutes greater than 0.")?,
        ),
    };
    let at = args["at"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut instant = None;
    let start = match (in_minutes, at) {
        (Some(_), Some(_)) => return Err("Give `in_minutes` or `at`, not both.".into()),
        (None, None) => return Err("Say when: `in_minutes` or `at`.".into()),
        (Some(m), None) => {
            let secs = (m * 60.0).round() as i64;
            let t = Timestamp::from_second(now.timestamp().as_second() + secs)
                .map_err(|_| "That is too far away.")?;
            // To the second, so "in 10 minutes" is ten minutes from now. Keep the instant:
            // the wall clock repeats an hour when daylight saving ends.
            instant = Some(t);
            t.to_zoned(now.time_zone().clone()).datetime()
        }
        (None, Some(s)) => parse_at(s, now)?,
    };
    // A one-time one must still be ahead; a repeating one starts from its next time.
    let tz = now.time_zone().clone();
    if repeat.is_none() {
        let t = match instant {
            Some(t) => t,
            None => at_zone(start, &tz)
                .ok_or("That time doesn't exist in this time zone.")?
                .timestamp(),
        };
        if t <= now.timestamp() {
            return Err(format!(
                "That time has already passed: it is {} now. Pick a time ahead.",
                when_words(now, now)
            ));
        }
        let max = Timestamp::from_second(now.timestamp().as_second() + MAX_MINUTES * 60)
            .unwrap_or(Timestamp::MAX);
        if t > max {
            return Err("That is too far away.".into());
        }
    }
    Ok(Request {
        kind,
        text,
        start,
        repeat,
        instant,
    })
}

/// `2026-12-18T13:40`, `2026-12-18 13:40`, with or without seconds; or a bare `13:40`, which
/// is the next time the clock shows it (today, or tomorrow when it has passed).
fn parse_at(s: &str, now: &Zoned) -> Result<DateTime, String> {
    let s = s.replace(' ', "T");
    if let Ok(dt) = s.parse::<DateTime>() {
        return Ok(dt);
    }
    // An offset or `Z` on the end: take the instant, then the person's wall clock.
    if let Ok(t) = s.parse::<Timestamp>() {
        return Ok(t.to_zoned(now.time_zone().clone()).datetime());
    }
    if let Ok(t) = s.parse::<jiff::civil::Time>() {
        let today = now.date().to_datetime(t);
        let tz = now.time_zone();
        let ahead = at_zone(today, tz).is_some_and(|z| z.timestamp() > now.timestamp());
        return if ahead {
            Ok(today)
        } else {
            today
                .checked_add(1.day())
                .map_err(|_| "That time is out of range.".to_string())
        };
    }
    Err(format!(
        "`at` must be a local date and time like 2026-12-18T09:00 (or a time like 09:00); got \"{s}\"."
    ))
}

/// The reminders and tasks, kept in `schedule.json`.
pub struct Schedule {
    path: PathBuf,
    items: Mutex<Vec<Item>>,
    /// Woken when something is added or cancelled, so the clock looks again.
    pub wake: tokio::sync::Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Schedule {
    pub fn open(path: PathBuf) -> Self {
        let items = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<Item>>(&bytes) {
                Ok(items) => items,
                Err(e) => {
                    eprintln!(
                        "planloopd: {} is unreadable ({e}); keeping a copy and starting empty",
                        path.display()
                    );
                    let _ = std::fs::copy(&path, path.with_extension("json.bad"));
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        Self {
            path,
            items: Mutex::new(items),
            wake: tokio::sync::Notify::new(),
        }
    }

    fn save(&self, items: &mut Vec<Item>) {
        // Finished ones go after a week.
        let now = Timestamp::now().as_second();
        items.retain(|i| {
            i.is_active()
                || i.ended
                    .as_deref()
                    .and_then(|e| e.parse::<Timestamp>().ok())
                    .is_none_or(|e| now - e.as_second() < KEEP_FINISHED_SECS)
        });
        match serde_json::to_vec_pretty(items) {
            Ok(bytes) => {
                if let Err(e) = atomic_write(&self.path, &bytes) {
                    eprintln!("planloopd: {}: {e}", self.path.display());
                }
            }
            Err(e) => eprintln!("planloopd: schedule: {e}"),
        }
    }

    /// Sets one up. `tz` is the person's time zone (an IANA name).
    pub fn add(
        &self,
        conv: &str,
        req: Request,
        tz: &str,
        client: Option<&str>,
    ) -> Result<Item, String> {
        zone(tz).ok_or_else(|| format!("unknown time zone {tz}"))?;
        let mut item = Item {
            id: new_id("sch_"),
            conv: conv.to_string(),
            kind: req.kind,
            text: req.text,
            time_zone: tz.to_string(),
            start: req.start.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
            repeat: req.repeat,
            next: None,
            state: "active".into(),
            created: now_ts(),
            ended: None,
            client: client.map(str::to_string),
            fired: 0,
            last_fired: None,
            hold_until: None,
            rang: None,
            checked: None,
            instant: req
                .instant
                .map(|t| rfc3339(&t.to_zoned(zone(tz).unwrap_or_else(TimeZone::system)))),
        };
        let next = item
            .next_after(Timestamp::now())
            .ok_or("That time has already passed.")?;
        item.next = Some(rfc3339(&next));
        let mut items = lock(&self.items);
        if items.iter().filter(|i| i.is_active()).count() >= MAX_ACTIVE {
            return Err(format!(
                "There are already {MAX_ACTIVE} reminders and tasks waiting. Cancel some first."
            ));
        }
        items.push(item.clone());
        self.save(&mut items);
        drop(items);
        self.wake.notify_one();
        Ok(item)
    }

    pub fn get(&self, id: &str) -> Option<Item> {
        lock(&self.items).iter().find(|i| i.id == id).cloned()
    }

    /// Cancels one that is still waiting. None: no such one, or it had already finished.
    pub fn cancel(&self, id: &str) -> Option<Item> {
        let mut items = lock(&self.items);
        let i = items.iter_mut().find(|i| i.id == id && i.is_active())?;
        i.state = "cancelled".into();
        i.next = None;
        i.rang = None;
        i.ended = Some(now_ts());
        let out = i.clone();
        self.save(&mut items);
        drop(items);
        self.wake.notify_one();
        Some(out)
    }

    /// The person marks a reminder that went off as done. None: no such one, or it isn't
    /// waiting for that (it hasn't gone off, or another device was first).
    pub fn check_off(&self, id: &str) -> Option<Item> {
        let mut items = lock(&self.items);
        let i = items.iter_mut().find(|i| i.id == id && i.rang.is_some())?;
        i.rang = None;
        i.checked = Some(now_ts());
        let out = i.clone();
        self.save(&mut items);
        Some(out)
    }

    /// A reminder that went off goes off again `minutes` from `now`. A repeating one keeps its
    /// own times too, so one that is sooner anyway stays the next.
    pub fn later(&self, id: &str, now: Timestamp, minutes: i64) -> Option<Item> {
        let mut items = lock(&self.items);
        let i = items.iter_mut().find(|i| i.id == id && i.rang.is_some())?;
        let again = Timestamp::from_second(now.as_second() + minutes * 60).ok()?;
        let own = i
            .next
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok())
            .filter(|t| i.is_active() && *t <= again);
        if own.is_none() {
            i.next = Some(rfc3339(&again.to_zoned(i.tz())));
        }
        i.state = "active".into();
        i.ended = None;
        i.rang = None;
        i.checked = None;
        let out = i.clone();
        self.save(&mut items);
        drop(items);
        self.wake.notify_one();
        Some(out)
    }

    /// Cancels every one in a conversation that is going away.
    pub fn cancel_conv(&self, conv: &str) -> Vec<Item> {
        let mut items = lock(&self.items);
        let mut out = Vec::new();
        for i in items.iter_mut().filter(|i| i.conv == conv && i.is_active()) {
            i.state = "cancelled".into();
            i.next = None;
            i.ended = Some(now_ts());
            out.push(i.clone());
        }
        if !out.is_empty() {
            self.save(&mut items);
        }
        out
    }

    /// Waiting ones (and, with `finished`, those that ended this week), soonest first.
    pub fn list(&self, conv: Option<&str>, finished: bool) -> Vec<Item> {
        let mut out: Vec<Item> = lock(&self.items)
            .iter()
            .filter(|i| conv.is_none_or(|c| i.conv == c))
            .filter(|i| finished || i.is_active())
            .cloned()
            .collect();
        out.sort_by_key(|i| {
            (
                !i.is_active(),
                i.next
                    .as_deref()
                    .and_then(|t| t.parse::<Timestamp>().ok())
                    .unwrap_or(Timestamp::MAX),
            )
        });
        out
    }

    /// The soonest time anything is due (or may be tried again).
    pub fn next_due(&self) -> Option<Timestamp> {
        lock(&self.items)
            .iter()
            .filter(|i| i.is_active())
            .filter_map(|i| {
                let next = i.next.as_deref()?.parse::<Timestamp>().ok()?;
                let hold = i
                    .hold_until
                    .as_deref()
                    .and_then(|h| h.parse::<Timestamp>().ok());
                Some(hold.map_or(next, |h| h.max(next)))
            })
            .min()
    }

    /// The ones due at `now`, not held back.
    pub fn due(&self, now: Timestamp) -> Vec<Item> {
        lock(&self.items)
            .iter()
            .filter(|i| i.is_active())
            .filter(|i| {
                i.next
                    .as_deref()
                    .and_then(|t| t.parse::<Timestamp>().ok())
                    .is_some_and(|t| t <= now)
            })
            .filter(|i| {
                i.hold_until
                    .as_deref()
                    .and_then(|h| h.parse::<Timestamp>().ok())
                    .is_none_or(|h| h <= now)
            })
            .cloned()
            .collect()
    }

    /// It went off (or was skipped): on to its next time after `now`, or finished.
    pub fn advance(&self, id: &str, now: Timestamp, fired: bool) -> Option<Item> {
        let mut items = lock(&self.items);
        let i = items.iter_mut().find(|i| i.id == id && i.is_active())?;
        if fired {
            i.fired += 1;
            i.last_fired = Some(now_ts());
            if i.kind == Kind::Reminder {
                i.rang = i.last_fired.clone();
                i.checked = None;
            }
        }
        i.hold_until = None;
        match i.next_after(now) {
            Some(n) if i.repeat.is_some() => i.next = Some(rfc3339(&n)),
            _ => {
                i.next = None;
                i.state = "done".into();
                i.ended = Some(now_ts());
            }
        }
        let out = i.clone();
        self.save(&mut items);
        Some(out)
    }

    /// A task's conversation is busy: try again a little later.
    pub fn hold(&self, id: &str, until: Timestamp) {
        let mut items = lock(&self.items);
        if let Some(i) = items.iter_mut().find(|i| i.id == id && i.is_active()) {
            i.hold_until = Some(until.to_string());
            self.save(&mut items);
        }
    }
}

/// How late an item is at `now`, in seconds (0 when on time).
pub fn lateness(item: &Item, now: Timestamp) -> i64 {
    item.next
        .as_deref()
        .and_then(|t| t.parse::<Timestamp>().ok())
        .map_or(0, |t| (now.as_second() - t.as_second()).max(0))
}

/// The tools the agent gets.
pub fn add_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(SCHEDULE_ADD),
        "description": "Set a reminder or schedule a task for later, once or repeating. A reminder goes off at the time with its words, as a notification on the user's iPhone and Mac and a message in this conversation. A task runs later as a new request in this conversation: write `text` as the request you will get then, with everything needed to do it (\"Check the weather in Huntington Beach and tell me if I need a jacket\"). Times are the user's own local time. Use it whenever the user asks to be reminded, or to have something done later or on a schedule. The result says when it will go off; tell the user that in one short sentence.",
        "parameters": {
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["reminder", "task"], "description": "reminder: just remind them. task: do something then."},
                "text": {"type": "string", "description": "For a reminder, what to remind them of, short (\"Take the laundry out\"). For a task, the request to carry out then."},
                "in_minutes": {"type": "number", "description": "How many minutes from now. Use this for \"in 10 minutes\" or \"in 2 hours\" (120)."},
                "at": {"type": "string", "description": "Or a local date and time, like 2026-12-19T09:00, or just a time like 17:30 for the next time the clock shows it. For a repeating one, the first time (the time of day it repeats at)."},
                "repeat": {
                    "type": "object",
                    "description": "Leave out for a one-time one.",
                    "properties": {
                        "every": {"type": "string", "enum": ["hour", "day", "weekday", "week", "month", "year"]},
                        "interval": {"type": "integer", "minimum": 1, "description": "Every this many (2 with week: every other week). Default 1."},
                        "days": {"type": "array", "items": {"type": "string", "enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]}, "description": "With week: which days."}
                    },
                    "required": ["every"],
                    "additionalProperties": false
                }
            },
            "required": ["kind", "text"],
            "additionalProperties": false
        }
    }})
}

pub fn list_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(SCHEDULE_LIST),
        "description": "List the user's reminders and scheduled tasks that haven't gone off yet, in every conversation, with when each goes off next.",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": false}
    }})
}

pub fn cancel_spec() -> Value {
    json!({"type": "function", "function": {
        "name": crate::tools::function_name(SCHEDULE_CANCEL),
        "description": "Cancel a reminder or scheduled task, by the id schedule__list or schedule__add gave. Use it when the user asks to cancel, stop or delete one. To change one, cancel it and set it again.",
        "parameters": {
            "type": "object",
            "properties": {"id": {"type": "string", "description": "Its id, such as sch_01J…"}},
            "required": ["id"],
            "additionalProperties": false
        }
    }})
}

/// What the agent is told about reminders, once, beside the tools.
pub const NOTES: &str = "You can set reminders and schedule tasks for later with schedule__add, list them with schedule__list and cancel them with schedule__cancel. Never tell the user you can't remind them or do things later. Reminders and tasks go off from the user's Mac even when the app is closed. The user sees each one as a card in the conversation with a Cancel button, so you don't need to repeat its details.";

/// Max active items listed inline in a subscription turn's `[Session context]` preamble,
/// keeping the preamble well within `MAX_TASK_BYTES`.
const MAX_INLINE_ACTIVE_ITEMS: usize = 15;
/// Longest preview of one active item's words in the preamble.
const MAX_ITEM_PREVIEW_CHARS: usize = 100;
/// The whole preamble stays within this many bytes, so the conversation (and always the
/// latest user message) keeps most of exeat's `MAX_TASK_BYTES` prompt budget.
pub const MAX_SUBSCRIPTION_PREAMBLE_BYTES: usize = 4900;

/// Format `now` in `tz_name` as an unambiguous local timestamp for prompts, e.g.
/// `Saturday, Dec 19, 2026, 7:38 PM PST (America/Los_Angeles, UTC-08:00)`.
pub fn format_local_clock(tz_name: &str, now: &Zoned) -> String {
    let dt = now.strftime("%A, %b %-d, %Y, %-I:%M %p").to_string();
    let abbr = now.strftime("%Z").to_string();
    let offset = now.strftime("%:z").to_string();
    if !abbr.is_empty() && abbr != offset && abbr != tz_name {
        format!("{dt} {abbr} ({tz_name}, UTC{offset})")
    } else {
        format!("{dt} ({tz_name}, UTC{offset})")
    }
}

/// Whether a persistent-scheduler directive may run on a subscription agent turn.
/// `Ask` is advertised to the CLI but only runs after the person approves it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DirectiveAccess {
    /// Never offered or run (denied by config, config unreadable, or a coding-workflow stage).
    #[default]
    Off,
    /// Runs only after the person approves it.
    Ask,
    /// Runs without asking.
    Allow,
}

impl DirectiveAccess {
    /// Offered to the CLI in the prompt (and its directives are parsed).
    pub fn offered(self) -> bool {
        self != DirectiveAccess::Off
    }
}

/// Which persistent-scheduler directives a subscription agent turn may use, from config.yaml's
/// `tools.approvals`. The default is all `Off`, which fails closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubscriptionScheduleCaps {
    pub add: DirectiveAccess,
    pub list: DirectiveAccess,
    pub cancel: DirectiveAccess,
}

impl SubscriptionScheduleCaps {
    pub fn any(&self) -> bool {
        self.add.offered() || self.list.offered() || self.cancel.offered()
    }

    pub fn access(&self, tool: &str) -> DirectiveAccess {
        match tool {
            SCHEDULE_ADD => self.add,
            SCHEDULE_LIST => self.list,
            SCHEDULE_CANCEL => self.cancel,
            _ => DirectiveAccess::Off,
        }
    }
}

/// Build the `[Session context]` preamble prepended to subscription CLI prompts so the CLI
/// always uses the user's local timezone and routes reminders/tasks to planloopd's persistent
/// scheduler rather than ephemeral session-only timers.
/// Chat-only guidance (issue #93): local file:// links are rewritten out of chat replies,
/// so ask the model not to produce them. Coding workflow stages are not rewritten.
/// Main chat turns are read-only (#104). Without this, a CLI asked for an edit tried to write,
/// was refused, and told the person to grant it file permissions, which no app can do.
/// For a turn whose agent can't reach Kip's tools because its image is being rebuilt.
pub const TOOLS_UPDATING_NOTE: &str = "[Kip is updating the part of itself that connects its tools here. Answer normally. If the user asks for something only those tools can do, say in plain words that Kip is finishing an update and to ask again in a few minutes. Never mention servers, MCP, containers or commands.]";

const READ_ONLY_CHAT_INSTRUCTION: &str = "\nThis turn is read-only. If the user asks for file changes, describe what you would change; planloop will switch to coding mode to apply edits. Never ask the user to grant file or /work permissions.";

/// Chat turns with Kip's own shell in the conversation's own folder. The agent's own tools are
/// off there too, but Kip's do the work and ask the person themselves, as they do for every other
/// model. Told "this turn is read-only", Claude refused to install or run anything and spoke of
/// a coding mode the person can't switch on.
fn workspace_chat_instruction(shell: &str, install: Option<&str>, write: Option<&str>) -> String {
    let mut out = format!(
        "\nYour own shell and file tools are off in this chat; Kip's work instead, in this conversation's folder. When the user asks for something to be run, built, installed or made, do it yourself: {shell} runs commands"
    );
    if let Some(write) = write {
        out.push_str(&format!(", {write} makes files"));
    }
    if let Some(install) = install {
        out.push_str(&format!(", {install} installs software"));
    }
    out.push_str(". Kip asks the user when a step needs their OK, so just call the tool. Never say this chat is read-only or needs another mode, and never ask the user to grant permissions.");
    out
}

const FILE_LINK_CHAT_INSTRUCTION: &str = "\nNever write file:// URLs or local file links (such as file:///Users/...) in replies; they do not open on the user's other devices. Refer to files by name or project-relative path in plain text or backticks.";

pub fn subscription_preamble(
    tz_name: &str,
    now: &Zoned,
    active_items: &[Item],
    caps: SubscriptionScheduleCaps,
) -> String {
    subscription_preamble_for(tz_name, now, active_items, caps, false)
}

/// Like [subscription_preamble]; `chat` adds the chat-only instruction about file:// links.
pub fn subscription_preamble_for(
    tz_name: &str,
    now: &Zoned,
    active_items: &[Item],
    caps: SubscriptionScheduleCaps,
    chat: bool,
) -> String {
    let clock = format_local_clock(tz_name, now);
    let mut out = format!(
        "[Session context]\n\
Current local time: {clock}\n\
User timezone: {tz_name}\n\
Always interpret, compute, and report all dates and times in {tz_name}, NEVER UTC. Ignore any container UTC clock."
    );

    if caps.any() {
        out.push_str(
            "\n\nPersistent scheduler (managed by planloopd on the user's Mac):\n\
- NEVER use built-in ephemeral or session-only timers/cron tools (such as CronCreate, ScheduleWakeup, sleep, or shell cron/at). They die when this headless turn exits and will never fire.\n\
- Reminders and tasks scheduled via planloopd persist outside this turn, fire on time even when the app is closed, and notify the user's Mac and iPhone.",
        );

        // The active-items list is filled in last, within whatever budget is left.
        const ACTIVE_SLOT: &str = "\u{0}ACTIVE_ITEMS\u{0}";
        let show_active = caps.list.offered() || caps.cancel.offered();
        if show_active {
            out.push_str(ACTIVE_SLOT);
        }

        if caps.add.offered() {
            out.push_str(&format!(
                "\n- To set a reminder or scheduled task, output this directive on its own line:\n\
  [[planloop:schedule.add {{\"kind\":\"reminder\",\"text\":\"Take the pizza out of the oven\",\"in_minutes\":2}}]]\n\
  Fields: \"kind\" (\"reminder\"|\"task\"), \"text\", and either \"in_minutes\" (number) or \"at\" (local \"YYYY-MM-DDTHH:MM\" or \"HH:MM\" in {tz_name}). Optional \"repeat\": {{\"every\":\"hour\"|\"day\"|\"weekday\"|\"week\"|\"month\"|\"year\",\"interval\":1,\"days\":[\"mon\",...]}}."
            ));
        }
        if caps.cancel.offered() {
            out.push_str(
                "\n- To cancel an active reminder/task by id, output on its own line:\n\
  [[planloop:schedule.cancel {\"id\":\"sch_...\"}]]",
            );
        }
        if caps.list.offered() {
            out.push_str(
                "\n- To list active reminders/tasks, answer from the list above or output on its own line:\n\
  [[planloop:schedule.list {}]]",
            );
        }
        if [caps.add, caps.list, caps.cancel].contains(&DirectiveAccess::Ask) {
            out.push_str(
                "\n- Some schedule changes need the user's approval; planloopd asks them and reports the result.",
            );
        }
        out.push_str(
            "\n- Include a short natural confirmation in the user's local timezone alongside any directive. Do not mention the directive syntax or claim the session must stay open; planloopd runs the directive and strips it from the reply.",
        );
    }

    if chat {
        out.push_str(READ_ONLY_CHAT_INSTRUCTION);
        out.push_str(FILE_LINK_CHAT_INSTRUCTION);
        out.push('\n');
        out.push_str(crate::voice::REPLY_SHAPES);
    }
    out.push_str("\n[/Session context]");
    if show_active_slot(&out) {
        let slot = "\u{0}ACTIVE_ITEMS\u{0}";
        let budget = MAX_SUBSCRIPTION_PREAMBLE_BYTES.saturating_sub(out.len() - slot.len());
        let block = active_items_block(active_items, budget);
        out = out.replacen(slot, &block, 1);
    }
    cap_preamble(out)
}

/// Build an MCP-aware `[Session context]` preamble for subscription CLI turns where `planloop`
/// MCP tools are bridged directly. Preserves timezone and anti-ephemeral-timer guidance while
/// advertising the bridged `planloop` MCP tools and toolbox instructions.
pub fn subscription_mcp_preamble(
    tz_name: &str,
    now: &Zoned,
    tool_names: &[String],
    instructions: &std::collections::BTreeMap<String, String>,
) -> String {
    subscription_mcp_preamble_for(tz_name, now, tool_names, instructions, None, false, false)
}

/// Like [subscription_mcp_preamble]; `chat` adds the chat-only instruction about file:// links,
/// and `skills` is the list of what the agent knows how to do (`crate::skills`), which gets
/// room of its own.
pub fn subscription_mcp_preamble_for(
    tz_name: &str,
    now: &Zoned,
    tool_names: &[String],
    instructions: &std::collections::BTreeMap<String, String>,
    skills: Option<&str>,
    chat: bool,
    own_folder: bool,
) -> String {
    let clock = format_local_clock(tz_name, now);
    let mut out = format!(
        "[Session context]\n\
Current local time: {clock}\n\
User timezone: {tz_name}\n\
Always interpret, compute, and report all dates and times in {tz_name}, NEVER UTC. Ignore any container UTC clock.\n\n\
Planloop MCP tools (server `planloop`):\n\
- NEVER use built-in ephemeral or session-only timers/cron tools (such as CronCreate, ScheduleWakeup, sleep, or shell cron/at). They die when this headless turn exits and will never fire.\n\
- Use the `planloop` MCP tools directly (do NOT output `[[planloop:...]]` text directives).\n\
- If they can't be reached, tell the user in plain words that Kip's tools aren't answering right now. Never mention servers, MCP, commands or error codes."
    );
    if !tool_names.is_empty() {
        let list = tool_names.join(", ");
        out.push_str(&format!("\n- Available `planloop` MCP tools: {list}"));
    }
    // Skills bring their own room, and come first: whatever is cut for length, they aren't.
    let mut max = MAX_SUBSCRIPTION_PREAMBLE_BYTES;
    if let Some(skills) = skills {
        out.push_str(&format!("\n\n{skills}\n"));
        max += skills.len().min(crate::skills::MAX_PROMPT_BYTES) + 3;
    }
    // Before the servers' own notes, so a long note never crowds these out of the budget.
    let tool = |end: &str| tool_names.iter().find(|n| n.ends_with(end));
    if let (Some(search), Some(write)) = (tool("memory__search"), tool("memory__write")) {
        out.push_str(&format!(
            "\n- What the user asked you to remember, in any conversation, is in memory. Call {search} before you say you don't know something about them, and whenever an answer depends on their preferences, people or plans. Save with {write} only when they ask"
        ));
        match tool("memory__delete") {
            Some(delete) => out.push_str(&format!(
                "; when they ask you to forget something, find the note and call {delete}."
            )),
            None => out.push('.'),
        }
    }
    if chat {
        // Kip's name for a tool, or the plain one a client without Kip's voice sees.
        let named = |kip: &str, plain: &str| {
            tool_names
                .iter()
                .find(|n| *n == kip || *n == plain)
                .map(String::as_str)
        };
        match named("shell__exec", "exeat__exec") {
            Some(shell) if own_folder => out.push_str(&workspace_chat_instruction(
                shell,
                named("software__install", "exeat__install"),
                named("files__write", "exeat__write"),
            )),
            _ => out.push_str(READ_ONLY_CHAT_INSTRUCTION),
        }
        out.push_str(FILE_LINK_CHAT_INSTRUCTION);
        out.push('\n');
        out.push_str(crate::voice::REPLY_SHAPES);
    }
    const CLOSE: &str = "\n[/Session context]";
    for (server, text) in instructions {
        let note = format!("\n- {server}: {}", text.trim());
        if out.len() + note.len() + CLOSE.len() <= max {
            out.push_str(&note);
        } else {
            let room = max.saturating_sub(out.len() + CLOSE.len() + server.len() + 6);
            if room >= 32 {
                let clipped = clip_chars(text.trim(), room);
                out.push_str(&format!("\n- {server}: {clipped}"));
            }
            break;
        }
    }
    out.push_str(CLOSE);
    cap_preamble_at(out, max)
}

fn show_active_slot(out: &str) -> bool {
    out.contains("\u{0}ACTIVE_ITEMS\u{0}")
}

/// The active reminders/tasks list, at most BUDGET bytes. Items are listed in order; when
/// they do not all fit, the rest are summarized as "... (+N more active)".
fn active_items_block(active_items: &[Item], budget: usize) -> String {
    if active_items.is_empty() {
        let none = "\n- Active reminders/tasks: none.";
        return if none.len() <= budget {
            none.to_string()
        } else {
            String::new()
        };
    }
    let head = "\n- Active reminders/tasks:";
    let shown_cap = active_items.len().min(MAX_INLINE_ACTIVE_ITEMS);
    let lines: Vec<String> = active_items
        .iter()
        .take(shown_cap)
        .map(|i| format!("\n  {}", short_item_line(i)))
        .collect();
    let more_note = |n: usize| format!("\n  ... (+{n} more active)");
    // Try to show as many as fit, leaving room for the "more" note when some are left out.
    for shown in (0..=lines.len()).rev() {
        let hidden = active_items.len() - shown;
        let mut block = String::from(head);
        for l in &lines[..shown] {
            block.push_str(l);
        }
        if hidden > 0 {
            block.push_str(&more_note(hidden));
        }
        if block.len() <= budget {
            return block;
        }
    }
    String::new()
}

/// One active item as a short line: its words clipped to MAX_ITEM_PREVIEW_CHARS.
fn short_item_line(item: &Item) -> String {
    let line = item.line();
    let Some(open) = line.find('"') else {
        return clip_chars(&line, MAX_ITEM_PREVIEW_CHARS + 60);
    };
    let rest = &line[open + 1..];
    let Some(close) = rest.rfind("\": ") else {
        return clip_chars(&line, MAX_ITEM_PREVIEW_CHARS + 60);
    };
    let text = &rest[..close];
    format!(
        "{}\"{}\"{}",
        &line[..open],
        clip_chars(text, MAX_ITEM_PREVIEW_CHARS),
        &rest[close + 1..]
    )
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Keep the preamble within MAX_SUBSCRIPTION_PREAMBLE_BYTES, cutting on a char boundary
/// and keeping the closing tag.
fn cap_preamble(out: String) -> String {
    cap_preamble_at(out, MAX_SUBSCRIPTION_PREAMBLE_BYTES)
}

fn cap_preamble_at(out: String, max: usize) -> String {
    if out.len() <= max {
        return out;
    }
    let close = "\n[/Session context]";
    let mut end = max - close.len();
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{close}", &out[..end])
}

/// A parsed `[[planloop:schedule.<op> <json>]]` directive emitted by a subscription CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionDirective {
    pub tool: String,
    pub args: Value,
}

/// Result of extracting subscription scheduler directives from a CLI turn's output.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDirectives {
    pub directives: Vec<SubscriptionDirective>,
    pub errors: Vec<String>,
    pub visible_reply: String,
}

const DIRECTIVE_PREFIX: &str = "[[planloop:schedule.";

/// If LINE (already trimmed, optionally wrapped in single backticks) is a schedule directive,
/// return (directive text without the wrapping `]]`, whether it was backtick-wrapped).
/// The closing `]]` is found only outside JSON strings and after the JSON value ends, so
/// a `]]` inside the reminder text does not end it early.
fn directive_body(line: &str) -> Option<(&str, bool)> {
    let (body, quoted) = match line
        .strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .map(str::trim)
    {
        Some(inner) if inner.starts_with("[[planloop:") => (inner, true),
        _ => (line, false),
    };
    let rest = body.strip_prefix("[[planloop:")?;
    let mut in_string = false;
    let mut escape = false;
    let mut depth = 0usize;
    let mut json_done = false;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            if escape {
                escape = false;
            } else if c == b'\\' {
                escape = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if depth > 0 {
            match c {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        json_done = true;
                    }
                }
                _ => {}
            }
        } else if !json_done && (c == b'{' || c == b'[') {
            depth = 1;
        } else if json_done && c == b']' && bytes.get(i + 1) == Some(&b']') {
            if rest[i + 2..].trim().is_empty() {
                return Some((&rest[..i], quoted));
            }
            return None;
        }
        i += 1;
    }
    // No JSON (e.g. schedule.list): a trailing `]]` closes it.
    if !json_done {
        if let Some(inner) = rest.strip_suffix("]]") {
            return Some((inner, quoted));
        }
    }
    None
}

/// Parse and strip `[[planloop:schedule.(add|list|cancel) {...}]]` directive lines from a subscription CLI's reply. Leaves all
/// non-directive prose intact.
pub fn parse_subscription_directives(output: &str) -> ParsedDirectives {
    let mut directives = Vec::new();
    let mut errors = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut stripped_any = false;

    for raw_line in output.lines() {
        if let Some((inner, _)) = directive_body(raw_line.trim()) {
            let inner = inner.trim();
            let (op, rest) = match inner.find(char::is_whitespace) {
                Some(idx) => (&inner[..idx], inner[idx..].trim()),
                None => (inner, ""),
            };
            if matches!(op, SCHEDULE_ADD | SCHEDULE_LIST | SCHEDULE_CANCEL) {
                stripped_any = true;
                let json_str = if rest.is_empty() && op == SCHEDULE_LIST {
                    "{}"
                } else {
                    rest
                };
                match serde_json::from_str::<Value>(json_str) {
                    Ok(v) if v.is_object() => {
                        directives.push(SubscriptionDirective {
                            tool: op.to_string(),
                            args: v,
                        });
                    }
                    Ok(_) => {
                        errors.push(format!("`{op}` directive arguments must be a JSON object."));
                    }
                    Err(e) => {
                        errors.push(format!("Could not parse `{op}` directive JSON: {e}"));
                    }
                }
                continue;
            }
        }
        kept.push(raw_line);
    }

    let cleaned = if stripped_any {
        strip_empty_code_fences(&kept)
    } else {
        kept
    };

    let mut visible = String::new();
    let mut blank_run = 0usize;
    for line in cleaned {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !visible.is_empty() {
                visible.push('\n');
            }
        } else {
            blank_run = 0;
            if !visible.is_empty() {
                visible.push('\n');
            }
            visible.push_str(line);
        }
    }

    ParsedDirectives {
        directives,
        errors,
        visible_reply: visible.trim().to_string(),
    }
}

fn strip_empty_code_fences<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut out: Vec<&'a str> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.starts_with("```") {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() && lines[j].trim() == "```" {
                i = j + 1;
                continue;
            }
        }
        out.push(lines[i]);
        i += 1;
    }
    out
}

/// Streaming filter that suppresses `[[planloop:schedule....]]` directives from live SSE assistant deltas so
/// raw directive tags never flash in the UI while a CLI streams. It only treats a directive
/// as starting at the beginning of a line (after optional spaces and one backtick), matching
/// `parse_subscription_directives`, and finds the end by tracking JSON string/escape state and bracket depth, so
/// a `]]` inside the reminder text never ends it early.
pub struct SubscriptionDirectiveStreamFilter {
    /// Text at the start of the current line not yet decided on (spaces, backtick, prefix).
    pending: String,
    /// The current line can still turn out to be a directive.
    at_line_start: bool,
    in_directive: bool,
    in_string: bool,
    escape: bool,
    depth: usize,
    json_started: bool,
    json_done: bool,
    /// Saw one closing `]` outside JSON; waiting for the second.
    saw_close: bool,
    /// Directive closed; swallow the rest of the line (closing backtick, spaces, newline).
    eat_rest_of_line: bool,
}

impl Default for SubscriptionDirectiveStreamFilter {
    fn default() -> Self {
        Self {
            pending: String::new(),
            at_line_start: true,
            in_directive: false,
            in_string: false,
            escape: false,
            depth: 0,
            json_started: false,
            json_done: false,
            saw_close: false,
            eat_rest_of_line: false,
        }
    }
}

impl SubscriptionDirectiveStreamFilter {
    fn reset_directive(&mut self) {
        self.in_directive = false;
        self.in_string = false;
        self.escape = false;
        self.depth = 0;
        self.json_done = false;
        self.json_started = false;
        self.saw_close = false;
    }

    pub fn push(&mut self, chunk: &str) -> String {
        let mut out = String::new();
        for ch in chunk.chars() {
            if self.eat_rest_of_line {
                if ch == '\n' {
                    self.eat_rest_of_line = false;
                    self.at_line_start = true;
                }
                continue;
            }

            if self.in_directive {
                self.pending.push(ch);
                if ch == '\n' {
                    // Directives are one line: an unclosed one is plain text.
                    out.push_str(&self.pending);
                    self.pending.clear();
                    self.reset_directive();
                    self.at_line_start = true;
                    continue;
                }
                if self.advance(ch) {
                    self.pending.clear();
                    self.reset_directive();
                    self.eat_rest_of_line = true;
                }
                continue;
            }

            if self.at_line_start {
                self.pending.push(ch);
                if ch == '\n' {
                    out.push_str(&self.pending);
                    self.pending.clear();
                    continue;
                }
                let t = self.pending.trim_start_matches([' ', '\t']);
                let t = t.strip_prefix('`').unwrap_or(t);
                if t == DIRECTIVE_PREFIX {
                    self.in_directive = true;
                    self.at_line_start = false;
                } else if !DIRECTIVE_PREFIX.starts_with(t) {
                    out.push_str(&self.pending);
                    self.pending.clear();
                    self.at_line_start = false;
                }
                continue;
            }

            out.push(ch);
            if ch == '\n' {
                self.at_line_start = true;
            }
        }
        out
    }

    /// Feed one char of a directive body; true when the closing `]]` is complete.
    fn advance(&mut self, ch: char) -> bool {
        if self.in_string {
            if self.escape {
                self.escape = false;
            } else if ch == '\\' {
                self.escape = true;
            } else if ch == '"' {
                self.in_string = false;
            }
            self.saw_close = false;
            return false;
        }
        if self.depth > 0 {
            match ch {
                '"' => self.in_string = true,
                '{' | '[' => self.depth += 1,
                '}' | ']' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        self.json_done = true;
                    }
                }
                _ => {}
            }
            self.saw_close = false;
            return false;
        }
        if !self.json_done && (ch == '{' || ch == '[') {
            self.depth = 1;
            self.json_started = true;
            self.saw_close = false;
            return false;
        }
        if ch == ']' {
            if self.saw_close {
                // Close when there was no JSON, or the JSON value has ended.
                return self.json_done || !self.json_started;
            }
            self.saw_close = true;
            return false;
        }
        self.saw_close = false;
        false
    }

    pub fn finish(&mut self) -> String {
        if self.in_directive || self.eat_rest_of_line {
            self.pending.clear();
            self.reset_directive();
            self.eat_rest_of_line = false;
            String::new()
        } else {
            std::mem::take(&mut self.pending)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn la() -> TimeZone {
        TimeZone::get("America/Los_Angeles").unwrap()
    }

    fn at(s: &str) -> Zoned {
        s.parse::<DateTime>().unwrap().to_zoned(la()).unwrap()
    }

    fn dt(s: &str) -> DateTime {
        s.parse().unwrap()
    }

    fn rep(every: Every, interval: u32, days: &[&str]) -> Repeat {
        Repeat {
            every,
            interval,
            days: days.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn in_ten_minutes_is_ten_minutes_from_now() {
        let now = at("2026-12-18T13:30:15");
        let r = parse_request(
            &json!({"kind": "reminder", "text": "Call Mom", "in_minutes": 10}),
            &now,
        )
        .unwrap();
        assert_eq!(r.start, dt("2026-12-18T13:40:15"));
        assert_eq!(r.kind, Kind::Reminder);
        assert!(r.repeat.is_none());
    }

    #[test]
    fn a_bare_time_is_the_next_time_the_clock_shows_it() {
        let now = at("2026-12-18T13:30");
        let later = parse_request(
            &json!({"kind": "reminder", "text": "x", "at": "17:30"}),
            &now,
        )
        .unwrap();
        assert_eq!(later.start, dt("2026-12-18T17:30"));
        let morning = parse_request(
            &json!({"kind": "reminder", "text": "x", "at": "09:00"}),
            &now,
        )
        .unwrap();
        assert_eq!(morning.start, dt("2026-12-19T09:00"));
    }

    #[test]
    fn a_past_one_time_is_refused_and_says_the_time_now() {
        let now = at("2026-12-18T13:30");
        let e = parse_request(
            &json!({"kind": "reminder", "text": "x", "at": "2026-12-18T09:00"}),
            &now,
        )
        .err()
        .unwrap();
        assert!(e.contains("already passed") && e.contains("1:30 PM"), "{e}");
    }

    #[test]
    fn bad_arguments_get_plain_errors() {
        let now = at("2026-12-18T13:30");
        let p = |v: Value| parse_request(&v, &now).err().unwrap();
        assert!(p(json!({"kind": "alarm", "text": "x", "in_minutes": 1})).contains("kind"));
        assert!(p(json!({"kind": "task", "text": " ", "in_minutes": 1})).contains("empty"));
        assert!(p(json!({"kind": "task", "text": "x"})).contains("Say when"));
        assert!(
            p(json!({"kind": "task", "text": "x", "in_minutes": 1, "at": "10:00"}))
                .contains("not both")
        );
        assert!(
            p(json!({"kind": "task", "text": "x", "in_minutes": -3})).contains("greater than 0")
        );
        assert!(p(json!({"kind": "task", "text": "x", "at": "tomorrow"})).contains("local date"));
        assert!(p(
            json!({"kind": "task", "text": "x", "at": "09:00", "repeat": {"every": "fortnight"}})
        )
        .contains("repeat"));
        assert!(p(json!({"kind": "task", "text": "x", "at": "09:00", "repeat": {"every": "day", "days": ["mon"]}})).contains("days"));
    }

    #[test]
    fn daily_keeps_the_wall_clock_across_daylight_saving() {
        // March 8, 2026 is the spring-forward day in Los Angeles.
        let r = rep(Every::Day, 1, &[]);
        let n = next_after(
            dt("2026-03-07T09:00"),
            &la(),
            Some(&r),
            at("2026-03-07T10:00").timestamp(),
        )
        .unwrap();
        assert_eq!(n.datetime(), dt("2026-03-08T09:00"));
        assert_eq!(n.offset().seconds(), -7 * 3600);
        let n2 = next_after(dt("2026-03-07T09:00"), &la(), Some(&r), n.timestamp()).unwrap();
        assert_eq!(n2.datetime(), dt("2026-03-09T09:00"));
    }

    #[test]
    fn weekdays_skip_the_weekend() {
        let r = rep(Every::Weekday, 1, &[]);
        // Friday Dec 18, 2026, after 9: next is Monday the 21st.
        let n = next_after(
            dt("2026-12-18T09:00"),
            &la(),
            Some(&r),
            at("2026-12-18T09:30").timestamp(),
        )
        .unwrap();
        assert_eq!(n.datetime(), dt("2026-12-21T09:00"));
    }

    #[test]
    fn weekly_on_chosen_days_and_every_other_week() {
        let r = rep(Every::Week, 1, &["tue", "thu"]);
        // Start Friday the 18th: first is Tuesday the 22nd, then Thursday the 24th.
        let s = dt("2026-12-18T18:00");
        let a = next_after(s, &la(), Some(&r), at("2026-12-18T12:00").timestamp()).unwrap();
        assert_eq!(a.datetime(), dt("2026-12-22T18:00"));
        let b = next_after(s, &la(), Some(&r), a.timestamp()).unwrap();
        assert_eq!(b.datetime(), dt("2026-12-24T18:00"));

        let other = rep(Every::Week, 2, &[]);
        let a = next_after(s, &la(), Some(&other), at("2026-12-18T19:00").timestamp()).unwrap();
        assert_eq!(a.datetime(), dt("2027-01-01T18:00"));
    }

    #[test]
    fn hourly_and_monthly() {
        let h = rep(Every::Hour, 2, &[]);
        let n = next_after(
            dt("2026-12-18T08:00"),
            &la(),
            Some(&h),
            at("2026-12-18T13:30").timestamp(),
        )
        .unwrap();
        assert_eq!(n.datetime(), dt("2026-12-18T14:00"));
        let m = rep(Every::Month, 1, &[]);
        let n = next_after(
            dt("2026-01-31T09:00"),
            &la(),
            Some(&m),
            at("2026-02-01T00:00").timestamp(),
        )
        .unwrap();
        assert_eq!(
            n.datetime(),
            dt("2026-02-28T09:00"),
            "clamped to the month's last day"
        );
        let n = next_after(dt("2026-01-31T09:00"), &la(), Some(&m), n.timestamp()).unwrap();
        assert_eq!(
            n.datetime(),
            dt("2026-03-31T09:00"),
            "counted from the start, so no drift"
        );
    }

    #[test]
    fn words_for_people() {
        let now = at("2026-12-18T13:30");
        assert_eq!(
            when_words(&at("2026-12-18T13:40"), &now),
            "today at 1:40 PM"
        );
        assert_eq!(
            when_words(&at("2026-12-19T09:00"), &now),
            "tomorrow at 9:00 AM"
        );
        assert_eq!(
            when_words(&at("2026-12-22T09:00"), &now),
            "Tuesday at 9:00 AM"
        );
        assert_eq!(
            when_words(&at("2026-12-30T09:00"), &now),
            "December 30 at 9:00 AM"
        );
        assert_eq!(
            when_words(&at("2027-01-05T09:00"), &now),
            "January 5, 2027 at 9:00 AM"
        );
        let s = dt("2026-12-18T09:00");
        assert_eq!(
            repeat_words(&rep(Every::Day, 1, &[]), s),
            "every day at 9:00 AM"
        );
        assert_eq!(
            repeat_words(&rep(Every::Weekday, 1, &[]), s),
            "every weekday at 9:00 AM"
        );
        assert_eq!(
            repeat_words(&rep(Every::Week, 1, &["thu", "mon"]), s),
            "every Monday and Thursday at 9:00 AM"
        );
        assert_eq!(
            repeat_words(&rep(Every::Week, 2, &[]), s),
            "every 2 weeks on Friday at 9:00 AM"
        );
        assert_eq!(repeat_words(&rep(Every::Hour, 3, &[]), s), "every 3 hours");
        assert_eq!(
            repeat_words(&rep(Every::Month, 1, &[]), s),
            "every month on the 18th at 9:00 AM"
        );
        assert_eq!(
            repeat_words(&rep(Every::Year, 1, &[]), s),
            "every year on December 18 at 9:00 AM"
        );
    }

    #[test]
    fn the_store_adds_fires_and_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let s = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let once = parse_request(
            &json!({"kind": "reminder", "text": "Tea", "in_minutes": 10}),
            &now,
        )
        .unwrap();
        let a = s
            .add("conv_AAAA1111", once, "America/Los_Angeles", Some("kip"))
            .unwrap();
        let daily = parse_request(
            &json!({"kind": "task", "text": "Check the mail", "at": "08:00", "repeat": {"every": "day"}}),
            &now,
        )
        .unwrap();
        let b = s
            .add("conv_AAAA1111", daily, "America/Los_Angeles", None)
            .unwrap();
        assert!(s.next_due().is_some());
        assert!(s.due(Timestamp::now()).is_empty());

        // An hour on, the reminder is due; firing it finishes it.
        let later = Timestamp::from_second(Timestamp::now().as_second() + 3600).unwrap();
        let due = s.due(later);
        assert!(due.iter().any(|i| i.id == a.id));
        let done = s.advance(&a.id, later, true).unwrap();
        assert_eq!(done.state, "done");
        assert_eq!(done.fired, 1);

        // The daily one moves on and has eight upcoming times a day apart.
        let v = s.get(&b.id).unwrap().view();
        assert_eq!(v["upcoming"].as_array().unwrap().len(), UPCOMING);
        assert!(v["repeats"]
            .as_str()
            .unwrap()
            .starts_with("Every day at 8:00 AM"));

        // Reopened from disk, the same.
        let again = Schedule::open(dir.path().join("schedule.json"));
        assert_eq!(again.list(None, true).len(), 2);
        assert_eq!(again.list(None, false).len(), 1);
        assert_eq!(again.cancel(&b.id).unwrap().state, "cancelled");
        assert!(again.cancel(&b.id).is_none(), "already cancelled");
        assert!(again.list(None, false).is_empty());
        assert!(again.next_due().is_none());
    }

    #[test]
    fn a_reminder_that_went_off_waits_for_done_or_ten_more_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let add = |args: Value| {
            let req = parse_request(&args, &now).unwrap();
            s.add("conv_AAAA1111", req, "America/Los_Angeles", None)
                .unwrap()
        };
        let secs = |t: &str| t.parse::<Timestamp>().unwrap().as_second();

        // Nothing to answer before it goes off.
        let once = add(json!({"kind": "reminder", "text": "stretch", "in_minutes": 10}));
        assert!(s.check_off(&once.id).is_none());
        assert!(s.later(&once.id, Timestamp::now(), 10).is_none());

        // It went off, and waits. Ten more minutes: it's on the clock again.
        let t = Timestamp::from_second(Timestamp::now().as_second() + 601).unwrap();
        let rang = s.advance(&once.id, t, true).unwrap();
        assert_eq!(rang.state, "done");
        assert!(rang.view()["rang"].is_string());
        let moved = s.later(&once.id, t, 10).unwrap();
        assert!(moved.is_active() && moved.rang.is_none());
        assert_eq!(secs(moved.next.as_deref().unwrap()), t.as_second() + 600);
        assert!(s.later(&once.id, t, 10).is_none(), "one tap, one move");

        // The second time, done: for every device, and once.
        let t2 = Timestamp::from_second(t.as_second() + 601).unwrap();
        assert!(s.due(t2).iter().any(|i| i.id == once.id));
        assert_eq!(s.advance(&once.id, t2, true).unwrap().fired, 2);
        let done = s.check_off(&once.id).unwrap();
        assert!(done.view()["checked"].is_string() && done.view()["rang"].is_null());
        assert!(s.check_off(&once.id).is_none());

        // A repeating one rings again in ten minutes, then keeps its own times.
        let daily = add(
            json!({"kind": "reminder", "text": "water the plants", "at": "08:00",
                               "repeat": {"every": "day"}}),
        );
        let first = secs(daily.next.as_deref().unwrap());
        let ring = Timestamp::from_second(first + 1).unwrap();
        let after = s.advance(&daily.id, ring, true).unwrap();
        let own = after.next.clone().unwrap();
        let moved = s.later(&daily.id, ring, 10).unwrap();
        assert_eq!(secs(moved.next.as_deref().unwrap()), first + 601);
        assert_eq!(moved.upcoming(2)[1].timestamp().as_second(), secs(&own));
        let again = Timestamp::from_second(first + 602).unwrap();
        assert_eq!(s.advance(&daily.id, again, true).unwrap().next, Some(own));

        // A task is Kip's to do, so there's nothing to mark.
        let task = add(json!({"kind": "task", "text": "check the mail", "in_minutes": 5}));
        s.advance(&task.id, t, true).unwrap();
        assert!(s.check_off(&task.id).is_none());
    }

    #[test]
    fn a_busy_task_is_held_and_deleting_a_conversation_cancels_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let s = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let r =
            parse_request(&json!({"kind": "task", "text": "x", "in_minutes": 1}), &now).unwrap();
        let a = s
            .add("conv_BBBB2222", r, "America/Los_Angeles", None)
            .unwrap();
        let later = Timestamp::from_second(Timestamp::now().as_second() + 120).unwrap();
        assert_eq!(s.due(later).len(), 1);
        s.hold(
            &a.id,
            Timestamp::from_second(later.as_second() + 60).unwrap(),
        );
        assert!(s.due(later).is_empty());
        assert_eq!(s.cancel_conv("conv_BBBB2222").len(), 1);
        assert!(s.list(Some("conv_BBBB2222"), false).is_empty());
    }

    #[test]
    fn monthly_repeats_keep_their_month_years_later() {
        let s = dt("2020-01-01T09:00");
        let m = rep(Every::Month, 1, &[]);
        let next = |after: &str| {
            next_after(s, &la(), Some(&m), at(after).timestamp())
                .unwrap()
                .datetime()
        };
        assert_eq!(next("2022-01-15T00:00"), dt("2022-02-01T09:00"));
        assert_eq!(next("2023-01-15T00:00"), dt("2023-02-01T09:00"));
        assert_eq!(next("2024-01-15T00:00"), dt("2024-02-01T09:00"));
        assert_eq!(next("2025-01-15T00:00"), dt("2025-02-01T09:00"));
        assert_eq!(next("2026-01-15T00:00"), dt("2026-02-01T09:00"));
        // Just before and just after an occurrence, years on.
        assert_eq!(next("2026-02-01T08:59"), dt("2026-02-01T09:00"));
        assert_eq!(next("2026-02-01T09:00"), dt("2026-03-01T09:00"));
        // Before the start: the start itself.
        assert_eq!(next("2019-06-01T00:00"), dt("2020-01-01T09:00"));

        // Every 3 months from January: January, April, July, October.
        let q = rep(Every::Month, 3, &[]);
        let n = next_after(s, &la(), Some(&q), at("2026-01-15T00:00").timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2026-04-01T09:00"));
        let n = next_after(s, &la(), Some(&q), at("2025-10-01T09:00").timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2026-01-01T09:00"));

        // Month ends stay counted from the start, years later: Jan 31 gives Feb 29 in 2024.
        let end = dt("2020-01-31T09:00");
        let n = next_after(end, &la(), Some(&m), at("2024-02-01T00:00").timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2024-02-29T09:00"));
        let n = next_after(end, &la(), Some(&m), n.timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2024-03-31T09:00"));
        let n = next_after(end, &la(), Some(&m), at("2026-02-01T00:00").timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2026-02-28T09:00"));

        // Yearly, decades on.
        let y = rep(Every::Year, 1, &[]);
        let n = next_after(s, &la(), Some(&y), at("2041-06-01T00:00").timestamp()).unwrap();
        assert_eq!(n.datetime(), dt("2042-01-01T09:00"));
    }

    fn stored(start: &str, repeat: Option<Repeat>, next: &str, instant: Option<&str>) -> Item {
        Item {
            id: "sch_TEST0001".into(),
            conv: "conv_TEST0001".into(),
            kind: Kind::Reminder,
            text: "x".into(),
            time_zone: "America/Los_Angeles".into(),
            start: start.into(),
            repeat,
            next: Some(next.into()),
            state: "active".into(),
            created: "2020-01-01T00:00:00Z".into(),
            ended: None,
            client: None,
            fired: 0,
            last_fired: None,
            hold_until: None,
            rang: None,
            checked: None,
            instant: instant.map(str::to_string),
        }
    }

    #[test]
    fn upcoming_monthly_times_keep_their_month_years_later() {
        let i = stored(
            "2020-01-01T09:00",
            Some(rep(Every::Month, 1, &[])),
            "2024-02-01T09:00:00-08:00",
            None,
        );
        let got: Vec<DateTime> = i.upcoming(4).iter().map(|z| z.datetime()).collect();
        assert_eq!(
            got,
            [
                dt("2024-02-01T09:00"),
                dt("2024-03-01T09:00"),
                dt("2024-04-01T09:00"),
                dt("2024-05-01T09:00"),
            ]
        );
        let i = stored(
            "2020-01-01T09:00",
            Some(rep(Every::Month, 1, &[])),
            "2026-02-01T09:00:00-08:00",
            None,
        );
        let got: Vec<DateTime> = i.upcoming(3).iter().map(|z| z.datetime()).collect();
        assert_eq!(
            got,
            [
                dt("2026-02-01T09:00"),
                dt("2026-03-01T09:00"),
                dt("2026-04-01T09:00"),
            ]
        );
    }

    #[test]
    fn in_minutes_keeps_its_instant_across_the_fall_back() {
        // November 1, 2026: at 2:00 AM PDT the clock goes back to 1:00 AM PST.
        let now = at("2026-11-01T00:30");
        assert_eq!(now.offset().seconds(), -7 * 3600);
        let r = parse_request(
            &json!({"kind": "reminder", "text": "x", "in_minutes": 120}),
            &now,
        )
        .unwrap();
        assert_eq!(r.start, dt("2026-11-01T01:30"));
        let want: Timestamp = "2026-11-01T09:30:00Z".parse().unwrap();
        assert_eq!(r.instant, Some(want), "01:30 PST, not 01:30 PDT");

        // The daemon adds it with its own clock, so check the stored item itself, as `add`
        // builds it, at the time it was asked for.
        let start = r.start.strftime("%Y-%m-%dT%H:%M:%S").to_string();
        let instant = rfc3339(&r.instant.unwrap().to_zoned(la()));
        let mut a = stored(&start, None, &instant, Some(&instant));
        a.next = a.next_after(now.timestamp()).map(|z| rfc3339(&z));
        assert_eq!(
            a.next.as_deref().map(|t| t.parse::<Timestamp>().unwrap()),
            Some(want)
        );
        let up = a.upcoming(UPCOMING);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].timestamp(), want);
        assert_eq!(up[0].offset().seconds(), -8 * 3600);
        assert_eq!(a.view()["upcoming"][0], "2026-11-01T01:30:00-08:00");

        // Saved and reopened from disk, still the later 1:30.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedule.json");
        std::fs::write(&path, serde_json::to_vec(&vec![&a]).unwrap()).unwrap();
        let s = Schedule::open(path);
        let b = s.get(&a.id).unwrap();
        assert_eq!(b.instant, a.instant);
        assert_eq!(b.upcoming(1)[0].timestamp(), want);

        // Not due at 01:30 PDT (08:30 UTC); due at 01:30 PST (09:30 UTC).
        let pdt: Timestamp = "2026-11-01T08:30:00Z".parse().unwrap();
        assert!(s.due(pdt).is_empty(), "an hour early");
        assert_eq!(s.due(want).len(), 1);
    }

    #[test]
    fn in_seconds_inside_the_repeated_hour_is_not_refused() {
        // 01:10 PST, the second time the clock shows 1:10. Ninety seconds on is 01:11:30 PST.
        let now: Zoned = "2026-11-01T01:10:00-08:00[America/Los_Angeles]"
            .parse()
            .unwrap();
        let r = parse_request(
            &json!({"kind": "reminder", "text": "x", "in_minutes": 1.5}),
            &now,
        )
        .unwrap();
        let want: Timestamp = "2026-11-01T09:11:30Z".parse().unwrap();
        assert_eq!(r.instant, Some(want));
        let mut i = stored(
            &r.start.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
            None,
            &rfc3339(&want.to_zoned(la())),
            Some(&rfc3339(&want.to_zoned(la()))),
        );
        i.repeat = r.repeat;
        assert_eq!(i.next_after(now.timestamp()).unwrap().timestamp(), want);
        assert!(i.next_after(want).is_none());
    }

    #[test]
    fn a_repeating_one_set_in_minutes_starts_at_its_instant_then_follows_the_wall_clock() {
        let now = at("2026-11-01T00:30");
        let r = parse_request(
            &json!({"kind": "task", "text": "x", "in_minutes": 120, "repeat": {"every": "day"}}),
            &now,
        )
        .unwrap();
        let start = r.start.strftime("%Y-%m-%dT%H:%M:%S").to_string();
        let instant = rfc3339(&r.instant.unwrap().to_zoned(la()));
        let i = stored(&start, r.repeat.clone(), &instant, Some(&instant));
        let first: Timestamp = "2026-11-01T09:30:00Z".parse().unwrap();
        assert_eq!(i.next_after(now.timestamp()).unwrap().timestamp(), first);
        let up: Vec<String> = i.upcoming(3).iter().map(rfc3339).collect();
        assert_eq!(
            up,
            [
                "2026-11-01T01:30:00-08:00",
                "2026-11-02T01:30:00-08:00",
                "2026-11-03T01:30:00-08:00",
            ]
        );
    }

    #[test]
    fn hourly_repeats_every_few_hours_keep_their_spacing_across_the_fall_back() {
        // in 120 minutes at 00:30 PDT is 01:30 PST (09:30 UTC), the second 1:30.
        let now = at("2026-11-01T00:30");
        for (interval, want) in [
            (
                2,
                [
                    "2026-11-01T01:30:00-08:00",
                    "2026-11-01T03:30:00-08:00",
                    "2026-11-01T05:30:00-08:00",
                    "2026-11-01T07:30:00-08:00",
                ],
            ),
            (
                3,
                [
                    "2026-11-01T01:30:00-08:00",
                    "2026-11-01T04:30:00-08:00",
                    "2026-11-01T07:30:00-08:00",
                    "2026-11-01T10:30:00-08:00",
                ],
            ),
            (
                1,
                [
                    "2026-11-01T01:30:00-08:00",
                    "2026-11-01T02:30:00-08:00",
                    "2026-11-01T03:30:00-08:00",
                    "2026-11-01T04:30:00-08:00",
                ],
            ),
        ] {
            let r = parse_request(
                &json!({"kind": "reminder", "text": "x", "in_minutes": 120,
                        "repeat": {"every": "hour", "interval": interval}}),
                &now,
            )
            .unwrap();
            let start = r.start.strftime("%Y-%m-%dT%H:%M:%S").to_string();
            let instant = rfc3339(&r.instant.unwrap().to_zoned(la()));
            let mut i = stored(&start, r.repeat.clone(), &instant, Some(&instant));
            i.next = i.next_after(now.timestamp()).map(|z| rfc3339(&z));
            let up: Vec<String> = i.upcoming(4).iter().map(rfc3339).collect();
            assert_eq!(up, want, "interval {interval}");
            // After the first firing, the next one is a full `interval` hours later.
            let first: Timestamp = "2026-11-01T09:30:00Z".parse().unwrap();
            let next = i.next_after(first).unwrap();
            assert_eq!(rfc3339(&next), want[1], "interval {interval}");
            assert_eq!(
                next.timestamp().as_second() - first.as_second(),
                i64::from(interval) * 3600
            );
        }
    }

    #[test]
    fn format_local_clock_includes_iana_and_offset() {
        let z = at("2026-12-19T19:38:00");
        let s = format_local_clock("America/Los_Angeles", &z);
        assert!(s.contains("Saturday, Dec 19, 2026, 7:38 PM"), "{s}");
        assert!(s.contains("America/Los_Angeles"), "{s}");
        assert!(s.contains("UTC-08:00"), "{s}");
    }

    #[test]
    fn subscription_preamble_forbids_ephemeral_timers_and_lists_active() {
        let dir = tempfile::tempdir().unwrap();
        let sched = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let req = parse_request(
            &json!({"kind": "reminder", "text": "Take pizza out", "in_minutes": 2}),
            &now,
        )
        .unwrap();
        let item = sched
            .add("conv_1", req, "America/Los_Angeles", None)
            .unwrap();

        let caps = SubscriptionScheduleCaps {
            add: DirectiveAccess::Allow,
            list: DirectiveAccess::Allow,
            cancel: DirectiveAccess::Allow,
        };
        let p = subscription_preamble(
            "America/Los_Angeles",
            &now,
            std::slice::from_ref(&item),
            caps,
        );
        assert!(p.contains("America/Los_Angeles"), "{p}");
        assert!(p.contains("NEVER UTC"), "{p}");
        assert!(p.contains("CronCreate"), "{p}");
        assert!(p.contains("[[planloop:schedule.add"), "{p}");
        assert!(p.contains("[[planloop:schedule.cancel"), "{p}");
        assert!(p.contains("Take pizza out"), "{p}");
        assert!(p.contains(&item.id), "{p}");

        let p_no_sched = subscription_preamble(
            "America/Los_Angeles",
            &now,
            &[item],
            SubscriptionScheduleCaps::default(),
        );
        assert!(p_no_sched.contains("America/Los_Angeles"), "{p_no_sched}");
        assert!(
            !p_no_sched.contains("[[planloop:schedule.add"),
            "{p_no_sched}"
        );
    }

    #[test]
    fn parse_subscription_directives_extracts_and_strips_cleanly() {
        let raw = "I've set a reminder for 7:40 PM PST.\n```\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Take the pizza out of the oven\",\"in_minutes\":2}]]\n```\n`[[planloop:schedule.cancel {\"id\":\"sch_abc\"}]]`\n[[planloop:schedule.list]]\nAnd normal [[other:tag]] stays.";
        let parsed = parse_subscription_directives(raw);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.directives.len(), 3);
        assert_eq!(parsed.directives[0].tool, SCHEDULE_ADD);
        assert_eq!(
            parsed.directives[0].args["text"],
            "Take the pizza out of the oven"
        );
        assert_eq!(parsed.directives[0].args["in_minutes"], 2);
        assert_eq!(parsed.directives[1].tool, SCHEDULE_CANCEL);
        assert_eq!(parsed.directives[1].args["id"], "sch_abc");
        assert_eq!(parsed.directives[2].tool, SCHEDULE_LIST);
        assert_eq!(
            parsed.visible_reply,
            "I've set a reminder for 7:40 PM PST.\nAnd normal [[other:tag]] stays."
        );
    }

    #[test]
    fn parse_subscription_directives_reports_malformed_json() {
        let raw = "Done!\n[[planloop:schedule.add {not json}]]";
        let parsed = parse_subscription_directives(raw);
        assert!(parsed.directives.is_empty());
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.visible_reply, "Done!");
    }

    #[test]
    fn stream_filter_hides_directives_across_chunk_boundaries() {
        let full = "Set for 7:40 PM.\n[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Pizza\",\"in_minutes\":2}]]\nAlso [1] and [[ok]].";
        let mut f = SubscriptionDirectiveStreamFilter::default();
        let mut out = String::new();
        for ch in full.chars() {
            let mut buf = [0u8; 4];
            out.push_str(&f.push(ch.encode_utf8(&mut buf)));
        }
        out.push_str(&f.finish());
        assert_eq!(out, "Set for 7:40 PM.\nAlso [1] and [[ok]].");
    }

    #[test]
    fn stream_filter_tracks_json_strings_when_text_contains_closing_brackets() {
        let directive = "[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"check [[foo]] later\",\"in_minutes\":2}]]";
        let full = format!("Sure.\n`{directive}`\n{directive}\nDone [x] [[y]].");
        let expected = "Sure.\nDone [x] [[y]].";
        for size in 1..=7 {
            let mut f = SubscriptionDirectiveStreamFilter::default();
            let mut out = String::new();
            let chars: Vec<char> = full.chars().collect();
            for part in chars.chunks(size) {
                let piece: String = part.iter().collect();
                out.push_str(&f.push(&piece));
            }
            out.push_str(&f.finish());
            assert_eq!(out, expected, "chunk size {size}");
            assert!(!out.contains("in_minutes"), "{out}");
        }
        let parsed = parse_subscription_directives(&full);
        assert_eq!(parsed.directives.len(), 2, "{parsed:?}");
        assert_eq!(parsed.directives[0].args["text"], "check [[foo]] later");
        assert_eq!(parsed.visible_reply, expected);
    }

    #[test]
    fn preamble_with_many_long_items_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let sched = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let mut items = Vec::new();
        for i in 0..15 {
            let text = format!("item {i} {}", "x".repeat(3900));
            let req = parse_request(
                &json!({"kind": "task", "text": text, "in_minutes": 600}),
                &now,
            )
            .unwrap();
            items.push(
                sched
                    .add("conv_1", req, "America/Los_Angeles", None)
                    .unwrap(),
            );
        }
        let caps = SubscriptionScheduleCaps {
            add: DirectiveAccess::Allow,
            list: DirectiveAccess::Allow,
            cancel: DirectiveAccess::Allow,
        };
        let p = subscription_preamble("America/Los_Angeles", &now, &items, caps);
        assert!(p.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES, "{}", p.len());
        assert!(p.starts_with("[Session context]"), "{p}");
        assert!(p.ends_with("[/Session context]"), "{p}");
        assert!(!p.contains(&"x".repeat(200)), "item text not clipped");
    }

    #[test]
    fn preamble_keeps_all_directive_syntaxes_with_many_long_emoji_items() {
        let dir = tempfile::tempdir().unwrap();
        let sched = Schedule::open(dir.path().join("schedule.json"));
        let now = Zoned::now().with_time_zone(la());
        let mut items = Vec::new();
        for i in 0..15 {
            let text = if i % 2 == 0 {
                format!("pizza \u{1F355} {i} {}", "\u{1F355}".repeat(900))
            } else {
                format!("task {i} {}", "y".repeat(3900))
            };
            let req = parse_request(
                &json!({"kind": "task", "text": text, "in_minutes": 600}),
                &now,
            )
            .unwrap();
            items.push(
                sched
                    .add("conv_1", req, "America/Los_Angeles", None)
                    .unwrap(),
            );
        }
        for ask in [false, true] {
            let access = if ask {
                DirectiveAccess::Ask
            } else {
                DirectiveAccess::Allow
            };
            let caps = SubscriptionScheduleCaps {
                add: access,
                list: access,
                cancel: access,
            };
            let p = subscription_preamble("America/Los_Angeles", &now, &items, caps);
            assert!(p.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES, "{}", p.len());
            assert!(std::str::from_utf8(p.as_bytes()).is_ok());
            assert!(!p.contains('\u{0}'), "placeholder leaked: {p}");
            for syntax in [
                "[[planloop:schedule.add {\"kind\":\"reminder\",\"text\":\"Take the pizza out of the oven\",\"in_minutes\":2}]]",
                "[[planloop:schedule.cancel {\"id\":\"sch_...\"}]]",
                "[[planloop:schedule.list {}]]",
            ] {
                assert!(p.contains(syntax), "missing {syntax} (ask={ask}):\n{p}");
            }
            assert!(p.contains("Include a short natural confirmation"), "{p}");
            assert!(p.ends_with("[/Session context]"), "{p}");
            assert!(p.contains("Active reminders/tasks:"), "{p}");
        }
    }

    #[test]
    fn skills_are_never_cut_from_the_preamble() {
        let now = jiff::Zoned::now();
        // As many tools as a Mac with everything connected has, and long notes.
        let mut tools: Vec<String> = (0..60).map(|i| format!("some_service__tool_{i}")).collect();
        tools.extend(["memory__search", "memory__write", "memory__delete"].map(String::from));
        let notes = [("a".to_string(), "x".repeat(4000))].into();
        let skills = format!(
            "{}last skill",
            "s".repeat(crate::skills::MAX_PROMPT_BYTES - 10)
        );
        let p =
            subscription_mcp_preamble_for("UTC", &now, &tools, &notes, Some(&skills), true, false);
        assert!(p.contains("last skill"), "{p}");
        assert!(p.ends_with("[/Session context]"), "{p}");
        let room = MAX_SUBSCRIPTION_PREAMBLE_BYTES + crate::skills::MAX_PROMPT_BYTES + 3;
        assert!(p.len() <= room, "{}", p.len());
    }

    #[test]
    fn subscription_mcp_preamble_preserves_tz_anti_ephemeral_and_instructions() {
        let now = at("2026-12-19T19:38:00");
        let tools = vec![
            "musterbook__memory__read".to_string(),
            "schedule__add".to_string(),
        ];
        let mut instr = std::collections::BTreeMap::new();
        instr.insert("musterbook".into(), "Use memory tools carefully.".into());
        let p = subscription_mcp_preamble("America/Los_Angeles", &now, &tools, &instr);
        assert!(p.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES);
        assert!(p.contains("America/Los_Angeles"), "{p}");
        assert!(p.contains("NEVER UTC"), "{p}");
        assert!(p.contains("CronCreate"), "{p}");
        assert!(p.contains("musterbook__memory__read"), "{p}");
        assert!(p.contains("Use memory tools carefully."), "{p}");
        assert!(p.contains("do NOT output `[[planloop:...]]`"), "{p}");
        assert!(p.ends_with("[/Session context]"), "{p}");
    }

    #[test]
    fn the_preamble_says_what_memory_is_for_even_when_the_notes_are_long() {
        let now = at("2026-12-19T19:38:00");
        // Everything Kip offers with every connection on, and a note that would fill the rest.
        let mut tools: Vec<String> = [
            "memory__search",
            "memory__read",
            "memory__write",
            "memory__append",
            "memory__delete",
        ]
        .map(String::from)
        .to_vec();
        tools.extend((0..45).map(|i| format!("reminders__tool_{i:02}")));
        let mut instr = std::collections::BTreeMap::new();
        instr.insert("GitHub".into(), "x".repeat(4000));
        instr.insert("memory".into(), "READ freely".into());
        let p = subscription_mcp_preamble_for("UTC", &now, &tools, &instr, None, true, false);
        assert!(p.contains("Call memory__search before you say you don't know"));
        assert!(p.contains("find the note and call memory__delete."), "{p}");
        assert!(p.contains(READ_ONLY_CHAT_INSTRUCTION));
        assert!(p.contains(crate::voice::REPLY_SHAPES));
        assert!(p.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES, "{}", p.len());
        // No memory, no promise of one.
        let p = subscription_mcp_preamble_for("UTC", &now, &tools[5..], &instr, None, true, false);
        assert!(!p.contains("remember, in any conversation"), "{p}");
    }

    #[test]
    fn a_chat_with_kips_shell_in_its_own_folder_does_the_work() {
        let now = at("2026-12-19T19:38:00");
        // A long server note can't crowd it out.
        let mut instr = std::collections::BTreeMap::new();
        instr.insert("files".into(), "x".repeat(4000));
        let mut tools: Vec<String> = [
            "files__write",
            "shell__exec",
            "software__install",
            "memory__search",
            "memory__read",
            "memory__write",
            "memory__append",
            "memory__delete",
        ]
        .map(String::from)
        .to_vec();
        tools.extend((0..45).map(|i| format!("reminders__tool_{i:02}")));
        let preamble = |tools: &[String], own: bool| {
            subscription_mcp_preamble_for("UTC", &now, tools, &instr, None, true, own)
        };
        let p = preamble(&tools, true);
        for part in [
            "shell__exec runs commands, files__write makes files, software__install installs software.",
            "Never say this chat is read-only or needs another mode",
            crate::voice::REPLY_SHAPES,
        ] {
            assert!(p.contains(part), "{part}: {p}");
        }
        assert!(!p.contains("This turn is read-only"), "{p}");
        assert!(p.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES, "{}", p.len());
        // A project folder, a chat whose edit was just declined, or no shell: as before.
        assert!(preamble(&tools, false).contains(READ_ONLY_CHAT_INSTRUCTION));
        assert!(preamble(&tools[3..], true).contains(READ_ONLY_CHAT_INSTRUCTION));
        // Clients without Kip's voice see the plain names.
        let plain = ["exeat__exec".to_string()];
        assert!(preamble(&plain, true).contains("exeat__exec runs commands. Kip asks"));
    }

    #[test]
    fn chat_preambles_say_the_turn_is_read_only_and_never_ask_for_permissions() {
        let now = at("2026-12-19T19:38:00");
        let line = "This turn is read-only. If the user asks for file changes, describe what you would change; planloop will switch to coding mode to apply edits. Never ask the user to grant file or /work permissions.";
        // A long server note can't crowd it out of the MCP preamble.
        let mut instr = std::collections::BTreeMap::new();
        instr.insert("exeat".into(), "x".repeat(4000));
        let tools = vec!["exeat__read".to_string()];
        let mcp = subscription_mcp_preamble_for("UTC", &now, &tools, &instr, None, true, false);
        assert!(mcp.contains(line), "{mcp}");
        assert!(mcp.len() <= MAX_SUBSCRIPTION_PREAMBLE_BYTES);
        let plain =
            subscription_preamble_for("UTC", &now, &[], SubscriptionScheduleCaps::default(), true);
        assert!(plain.contains(line), "{plain}");
        // Coding, plan and review turns don't get it.
        assert!(!subscription_mcp_preamble("UTC", &now, &tools, &instr).contains("read-only"));
        assert!(!subscription_preamble_for(
            "UTC",
            &now,
            &[],
            SubscriptionScheduleCaps::default(),
            false
        )
        .contains("read-only"));
    }
}
