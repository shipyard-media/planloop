//! Today's model use and the daily limit, for an app's settings.
//!
//! The counting and the limit live in exeat, which every frontier model call goes through.
//! planloopd passes them on in words an app can show, and adds an estimated cost for models
//! whose price it knows.
//!
//! - `GET /v1/usage`: today's tokens against the limit, when it resets, and the cost so far.
//! - `PUT /v1/usage/limit` `{"daily_tokens": 2000000}`: the limit for every day.
//!   `{"daily_tokens": null}` goes back to the standard limit (the one in exeat's policy).
//! - `POST /v1/usage/raise` `{"tokens": 1000000}`: more tokens for today only.
//!
//! - `PUT /v1/usage/request-limit`: how much one request may use ([`crate::request_limit`]).
//!
//! A change reaches every app on the event stream as `usage`.

use crate::config::{self, Config};
use crate::engine::{ApiError, Engine};
use crate::exeat;
use crate::settings;
use planloop_contract::redact_secrets;
use serde_json::{json, Value};

/// USD per million input and output tokens, Anthropic's own API rates (Dec 2026). Matched on
/// the model id with any date suffix.
const PRICES: &[(&str, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0),
    ("claude-fable-5-1", 10.0, 50.0),
    ("claude-fable-5", 10.0, 50.0),
    ("claude-opus-5-5", 4.0, 20.0),
    ("claude-opus-5", 5.0, 25.0),
    ("claude-opus-4-8", 5.0, 25.0),
    ("claude-opus-4-7", 5.0, 25.0),
    ("claude-opus-4-6", 5.0, 25.0),
    ("claude-sonnet-5-5", 2.0, 10.0),
    ("claude-sonnet-5", 2.0, 10.0),
    ("claude-sonnet-4-6", 3.0, 15.0),
    ("claude-haiku-5-5", 0.10, 0.50),
    ("claude-haiku-4-5", 1.0, 5.0),
];

/// When no model has run today, a limit in dollars assumes this share of input tokens.
/// An agent reads far more than it writes.
const INPUT_SHARE: f64 = 0.85;

/// `(input, output)` USD per million tokens, when the price is known.
pub fn price(model: &str) -> Option<(f64, f64)> {
    let id = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    PRICES
        .iter()
        .filter(|(name, _, _)| {
            id == *name
                || id
                    .strip_prefix(name)
                    .is_some_and(|rest| is_date_suffix(rest) || rest == "-latest")
        })
        .max_by_key(|(name, _, _)| name.len())
        .map(|&(_, i, o)| (i, o))
}

/// `-20251001` or `@20251001`.
fn is_date_suffix(rest: &str) -> bool {
    let digits = rest.strip_prefix('-').or_else(|| rest.strip_prefix('@'));
    digits.is_some_and(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
}

fn dollars(input: u64, output: u64, (pi, po): (f64, f64)) -> f64 {
    (input as f64 * pi + output as f64 * po) / 1_000_000.0
}

/// Estimate USD cost for a model call from token counts when the model's price is known.
pub fn estimate_cost_usd(model: &str, input_tokens: u64, output_tokens: u64) -> Option<f64> {
    price(model).map(|p| round_cents(dollars(input_tokens, output_tokens, p)))
}

/// What Claude's API asks for a token it stores and for one it had stored, against plain input.
const CACHE_WRITE: f64 = 1.25;
const CACHE_READ: f64 = 0.1;

/// The cost of a call or a day to a model with a known price, stored tokens at their own.
/// `cached` and `written` are part of `input`.
fn cached_dollars(input: u64, cached: u64, written: u64, output: u64, (pi, po): (f64, f64)) -> f64 {
    let plain = input.saturating_sub(cached).saturating_sub(written) as f64;
    let input = plain + cached as f64 * CACHE_READ + written as f64 * CACHE_WRITE;
    (input * pi + output as f64 * po) / 1_000_000.0
}

/// What a call to Claude's own API cost, when the model's price is known.
pub fn claude_cost_usd(
    model: &str,
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
) -> Option<f64> {
    price(model).map(|p| cached_dollars(input, cached, written, output, p))
}

/// The name a person knows a model by, from the aliases that use it.
fn model_name(cfg: Option<&Config>, model: &str) -> String {
    cfg.and_then(|c| c.models.aliases.values().find(|a| a.model == model))
        .map(settings::display_name)
        .unwrap_or_else(|| model.to_string())
}

/// exeat's `GET /v1/usage` answer, in the shape apps read.
pub fn shape(exeat: &Value, cfg: Option<&Config>, default_model: Option<&str>) -> Value {
    let client = &exeat["clients"][exeat::CLIENT];
    if client.is_null() {
        return json!({"available": false});
    }
    let num = |v: &Value| v.as_u64().unwrap_or(0);
    let mut models = Vec::new();
    let mut cost = 0.0;
    let mut priced_tokens = 0u64;
    let mut unpriced = 0u64;
    // The part of the reported cost that a model's own line has.
    let mut itemized = 0.0;
    if let Some(list) = client["models"].as_object() {
        for (model, m) in list {
            let (input, output) = (num(&m["input_tokens"]), num(&m["output_tokens"]));
            let mut row = json!({
                "model": model,
                "name": model_name(cfg, model),
                "tokens": input + output,
            });
            // What the provider charged, when it said, else what the tokens come to.
            let reported = m["reported_cost_usd"].as_f64();
            itemized += reported.unwrap_or(0.0);
            let (cached, written) = (
                num(&m["cached_input_tokens"]),
                num(&m["cache_write_tokens"]),
            );
            let known = reported.or_else(|| claude_cost_usd(model, input, cached, written, output));
            match known {
                Some(c) => {
                    cost += c;
                    priced_tokens += input + output;
                    row["cost_usd"] = json!(round_cents(c));
                }
                None => unpriced += input + output,
            }
            models.push(row);
        }
    }
    models.sort_by_key(|r| std::cmp::Reverse(num(&r["tokens"])));
    let used = num(&client["tokens"]);
    // Tokens no model line accounts for (older counters) have no known price either.
    unpriced += used.saturating_sub(priced_tokens + unpriced);
    // Dollars per million tokens: today's mix when every token has a price, else the default
    // model's with a typical mix.
    let per_million = if priced_tokens > 0 && unpriced == 0 {
        Some(cost / priced_tokens as f64 * 1_000_000.0)
    } else {
        default_model
            .and_then(price)
            .map(|(i, o)| INPUT_SHARE * i + (1.0 - INPUT_SHARE) * o)
    };
    let mut out = json!({
        "available": true,
        "used": used,
        "limit": client["limit"],
        "daily_limit": client["daily_limit"],
        "standard_limit": client["policy_limit"],
        "raised_today": num(&client["raised_today"]),
        "resets_at": exeat["resets_at"],
        "min_tokens": exeat["min_tokens"],
        "max_tokens": exeat["max_tokens"],
        "models": models,
    });
    if priced_tokens > 0 || used == 0 {
        out["cost_usd"] = json!(round_cents(cost));
        out["cost_complete"] = json!(unpriced == 0);
    }
    if let Some(r) = client["reported_cost_usd"].as_f64() {
        // A provider that reports its own cost (OpenRouter) is exact; add what no line above has.
        let r = (r - itemized).max(0.0);
        let base = out["cost_usd"].as_f64().unwrap_or(0.0);
        out["cost_usd"] = json!(round_cents(base + r));
    }
    if let Some(p) = per_million {
        out["usd_per_million_tokens"] = json!((p * 10_000.0).round() / 10_000.0);
    }
    out
}

fn round_cents(usd: f64) -> f64 {
    (usd * 10_000.0).round() / 10_000.0
}

fn unavailable(detail: &str) -> ApiError {
    eprintln!("planloopd: usage: {}", redact_secrets(detail));
    ApiError(
        503,
        "Today's usage can't be read right now. Make sure Kip is running on your Mac.".into(),
    )
}

impl Engine {
    async fn usage_call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        let c = exeat::Client::from_env().ok_or_else(|| unavailable("no exeat socket"))?;
        let r = c
            .request(method, path, body)
            .await
            .map_err(|e| unavailable(&e))?;
        if r.status == 404 && method == "GET" {
            // An exeat too old to keep a daily limit an app can change.
            return Ok(json!({"clients": {}}));
        }
        if !r.ok() {
            let msg = r.json()["error"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| r.error());
            if r.status == 400 {
                return Err(ApiError(400, friendly_limit_error(&msg)));
            }
            return Err(unavailable(&msg));
        }
        Ok(r.json())
    }

    /// Today's use against today's limit, for a run looking ahead ([`crate::long_run`]). `None`
    /// when exeat can't say; its own limit holds all the same.
    pub(crate) async fn usage_left(&self) -> Option<Left> {
        let r = exeat::Client::from_env()?
            .request("GET", "/v1/usage", None)
            .await
            .ok()
            .filter(|r| r.ok())?;
        let v = r.json();
        let client = v["clients"].get(exeat::CLIENT)?;
        Some(Left {
            limit: client["limit"].as_u64(),
            used: client["tokens"].as_u64().unwrap_or(0),
            resets_at: v["resets_at"].as_str().unwrap_or("").to_string(),
        })
    }

    fn usage_shape(&self, exeat: &Value) -> Value {
        let cfg = config::load(&self.paths.config()).ok();
        let default_model = cfg.as_ref().and_then(|c| {
            let alias = settings::effective_default(&self.paths, c);
            c.models
                .aliases
                .get(&alias)
                .map(|a| a.model.clone())
                .or_else(|| config::parse_discovered_alias(&alias).map(|(_, m)| m.to_string()))
        });
        let mut out = shape(exeat, cfg.as_ref(), default_model.as_deref());
        out["request_limit"] = crate::request_limit::view(&self.paths);
        out
    }

    /// `GET /v1/usage`.
    pub async fn usage(&self) -> Result<Value, ApiError> {
        let v = self.usage_call("GET", "/v1/usage", None).await?;
        Ok(self.usage_shape(&v))
    }

    /// `PUT /v1/usage/limit`.
    pub async fn set_usage_limit(&self, daily_tokens: Option<u64>) -> Result<Value, ApiError> {
        let body = json!({"client": exeat::CLIENT, "daily_tokens": daily_tokens});
        let v = self
            .usage_call("PUT", "/v1/usage/limit", Some(&body))
            .await?;
        let out = self.usage_shape(&v);
        self.emit("", "", json!({"type": "usage", "usage": out}));
        Ok(out)
    }

    /// `POST /v1/usage/raise`.
    pub async fn raise_usage_limit(&self, tokens: u64) -> Result<Value, ApiError> {
        let body = json!({"client": exeat::CLIENT, "tokens": tokens});
        let v = self
            .usage_call("POST", "/v1/usage/raise", Some(&body))
            .await?;
        let out = self.usage_shape(&v);
        self.emit("", "", json!({"type": "usage", "usage": out}));
        Ok(out)
    }
}

/// Tokens used today, and today's limit when there is one.
pub(crate) struct Left {
    pub limit: Option<u64>,
    pub used: u64,
    pub resets_at: String,
}

/// exeat's range message, without its name.
fn friendly_limit_error(msg: &str) -> String {
    if msg.contains("between") {
        "Choose a limit between 10,000 and 1 billion tokens.".into()
    } else {
        "That limit couldn't be saved.".into()
    }
}

/// What a run that stopped at the daily limit tells an app: `RunInfo.limit`.
pub fn limit_hit(code: &str, limit: &str, used: &str, resets_at: &str) -> Value {
    let n = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
    json!({
        "kind": if code == "daily_cost" { "dollars" } else { "tokens" },
        "limit": n(limit),
        "used": n(used),
        "resets_at": resets_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_match_ids_with_or_without_a_date_and_never_a_longer_name() {
        assert_eq!(price("claude-haiku-5-5"), Some((0.10, 0.50)));
        assert_eq!(price("claude-haiku-4-5-20251001"), Some((1.0, 5.0)));
        assert_eq!(price("anthropic/claude-sonnet-5-5"), Some((2.0, 10.0)));
        assert_eq!(price("claude-opus-5"), Some((5.0, 25.0)));
        assert_eq!(price("claude-opus-5-5"), Some((4.0, 20.0)));
        assert_eq!(price("claude-fable-5-2"), Some((8.0, 40.0)));
        assert_eq!(price("claude-opus-5-55"), None);
        assert_eq!(price("grok-4"), None);
        assert_eq!(price("gpt-5"), None);
    }

    fn exeat(models: Value, tokens: u64) -> Value {
        json!({
            "day": "2026-12-18", "resets_at": "2026-12-19T00:00:00Z",
            "min_tokens": 10000, "max_tokens": 1000000000u64,
            "clients": {"planloopd": {
                "tokens": tokens, "limit": 2_400_000, "daily_limit": 2_000_000,
                "policy_limit": 400_000, "raised_today": 400_000, "models": models,
            }},
        })
    }

    #[test]
    fn usage_names_models_and_estimates_cost_only_when_it_can() {
        let v = shape(
            &exeat(
                json!({"claude-haiku-5-5": {"input_tokens": 900_000, "output_tokens": 100_000}}),
                1_000_000,
            ),
            None,
            Some("claude-haiku-5-5"),
        );
        assert_eq!(v["available"], true);
        assert_eq!(v["used"], 1_000_000);
        assert_eq!(v["limit"], 2_400_000);
        assert_eq!(v["standard_limit"], 400_000);
        assert_eq!(v["raised_today"], 400_000);
        assert_eq!(v["cost_usd"], 0.14);
        assert_eq!(v["cost_complete"], true);
        assert_eq!(v["usd_per_million_tokens"], 0.14);
        assert_eq!(v["models"][0]["cost_usd"], 0.14);

        // A model with no known price: the cost is a floor and the dollar rate comes from the
        // default model.
        let v = shape(
            &exeat(
                json!({"claude-haiku-5-5": {"input_tokens": 1_000_000, "output_tokens": 0},
                       "grok-4": {"input_tokens": 500_000, "output_tokens": 0}}),
                1_500_000,
            ),
            None,
            Some("claude-sonnet-5-5"),
        );
        assert_eq!(v["cost_usd"], 0.1);
        assert_eq!(v["cost_complete"], false);
        assert_eq!(v["usd_per_million_tokens"], 3.2);
        assert_eq!(v["models"][0]["model"], "claude-haiku-5-5");

        // Only unpriced use: no dollar figure at all.
        let v = shape(
            &exeat(
                json!({"grok-4": {"input_tokens": 10, "output_tokens": 0}}),
                10,
            ),
            None,
            Some("grok-4"),
        );
        assert!(v.get("cost_usd").is_none());
        assert!(v.get("usd_per_million_tokens").is_none());

        assert_eq!(
            shape(&json!({"clients": {}}), None, None),
            json!({"available": false})
        );
    }

    #[test]
    fn stored_tokens_cost_less_and_a_reported_cost_counts_once() {
        // 100K plain, 100K stored and 800K read from the cache, at $0.10 a million.
        let line = json!({"input_tokens": 1_000_000, "output_tokens": 0,
            "cached_input_tokens": 800_000, "cache_write_tokens": 100_000});
        let v = shape(
            &exeat(json!({"claude-haiku-5-5": line}), 1_000_000),
            None,
            None,
        );
        assert_eq!(v["cost_usd"], 0.0305);
        assert_eq!(
            claude_cost_usd("claude-haiku-5-5", 1_000_000, 0, 0, 100_000),
            Some(0.15)
        );

        // OpenRouter says what it charged, for the model and for the day.
        let mut e = exeat(
            json!({"anthropic/claude-haiku-5.5": {"input_tokens": 900, "output_tokens": 100, "reported_cost_usd": 0.02},
                   "qwen/qwen3.8-flash": {"input_tokens": 900, "output_tokens": 100, "reported_cost_usd": 0.01}}),
            2_000,
        );
        e["clients"][exeat::CLIENT]["reported_cost_usd"] = json!(0.03);
        let v = shape(&e, None, None);
        assert_eq!(v["cost_usd"], 0.03);
        assert_eq!(v["cost_complete"], true);
        // Without the split by model, the total still counts.
        e["clients"][exeat::CLIENT]["models"] =
            json!({"qwen/x": {"input_tokens": 1, "output_tokens": 1}});
        assert_eq!(shape(&e, None, None)["cost_usd"], 0.03);
    }

    #[test]
    fn a_limit_hit_says_which_limit_and_when_it_resets() {
        let v = limit_hit("daily_tokens", "400000", "400512", "2026-12-19T00:00:00Z");
        assert_eq!(v["kind"], "tokens");
        assert_eq!(v["limit"], 400000.0);
        assert_eq!(v["used"], 400512.0);
        assert_eq!(limit_hit("daily_cost", "5", "5.2", "x")["kind"], "dollars");
    }
}
