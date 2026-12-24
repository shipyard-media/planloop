//! The plans one person signed in to: Claude, ChatGPT, Grok or Google AI (shipyard-media/kip#137).
//!
//! **The one place to ask which plans a person has.** Each person's planloopd (`spaces`) asks for
//! the person it serves and nobody else, so whatever picks a model or a coding agent asks here:
//!
//! - [`Engine::my_plans`] waits for the answer when it isn't known yet.
//! - [`Engine::my_plans_now`] answers from what is known, and looks again in the background.
//!
//! exeat keeps the sign-ins, a folder for each person, and answers a family member's space with
//! their id and their own sign-ins. An exeat from before that reports the owner's to everyone:
//! an answer that doesn't name this person counts as no plans (`exeat::theirs`).
//!
//! `/v1/plans` signs in and out from any of the person's own devices, their iPhone too. It takes
//! no key or token, only the short code a service's page shows, so it can be served on the
//! network where `/v1/coding-agents/{id}/sign-in`, which takes keys, can't.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config;
use crate::engine::{ApiError, Engine};
use crate::exeat::{PlanRow, SubscriptionAgentInfo};
use crate::{settings, spaces};

/// In a person's own `settings.json`. A family member's says whether they have a plan at all, so
/// the owner's planloopd can show that much and no more.
const HAS_PLAN: &str = "has_plan";
/// Plans whose sign-in ended: their tool said so, though the saved file is still there.
const ENDED: &str = "plans_ended";
/// The person was offered a plan of their own and answered, so Kip never asks again.
const OFFER_ANSWERED: &str = "plan_offer_answered";

/// exeat's name for the account sign-in of a plan.
fn method(plan: &str) -> String {
    match plan {
        "grok" => "grok-account".into(),
        _ => format!("{plan}-subscription"),
    }
}

fn known(plan: &str) -> Result<&str, ApiError> {
    config::SUBSCRIPTION_AGENTS
        .iter()
        .find(|p| **p == plan)
        .copied()
        .ok_or_else(|| ApiError::new(404, format!("no plan {plan}")))
}

/// Where a plan stands, for an app to say in its own words:
/// - `ready`: signed in, and it can answer
/// - `sign_in_again`: they were signed in, and the sign-in ended
/// - `sign_in`: this person can sign in now
/// - `adding`: its tool is being added to the Mac
/// - `not_added`: its tool isn't on the Mac, which only the person who set Kip up can change
/// - `unavailable`: it can't be signed in to on this Mac
fn state(row: &PlanRow, ended: bool) -> &'static str {
    match row.installed {
        Some(false) if row.building => "adding",
        Some(false) => "not_added",
        _ if row.signed_in && ended => "sign_in_again",
        _ if row.signed_in => "ready",
        _ if row.can_sign_in => "sign_in",
        _ => "unavailable",
    }
}

/// A sign-in under way in one shape, whichever service it is with:
/// `{state, url, show_code, paste_code, expires_in, error}`. `state` is `starting`, `waiting` (open `url`),
/// `done`, `failed` or `cancelled`. `show_code` is a code to type on the service's page, and
/// `paste_code` says the page shows one to bring back here. `expires_in` is the seconds left,
/// when exeat says.
fn progress(account: &Value) -> Value {
    if !account.is_object() {
        return Value::Null;
    }
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| account[*k].as_str())
            .map_or(Value::Null, |s| json!(s))
    };
    let state = match account["status"].as_str().or(account["state"].as_str()) {
        Some("pending" | "starting") if account["url"].is_null() => "starting",
        Some("pending" | "starting" | "waiting" | "needs_code") => "waiting",
        Some("signed_in" | "signed-in") => "done",
        Some("cancelled") => "cancelled",
        _ => "failed",
    };
    json!({
        "state": state,
        "url": text(&["url"]),
        "show_code": text(&["user_code", "code"]),
        "paste_code": account["needs_code"].as_bool() == Some(true),
        "expires_in": account["expires_in"].as_u64(),
        "error": text(&["error"]),
    })
}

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
        "429",
    ]
    .iter()
    .any(|w| l.contains(w))
}

/// Whether the chat's own model may answer a job in the place of a plan that failed.
///
/// **What happens when a family member's plan runs out is not decided yet** (kip#137): wait for
/// it, or go on with the family's key. This is the one place that says. Until then the run stops
/// and says why, so nobody spends the owner's money without a word about it.
pub(crate) fn chat_model_may_answer(error: &str, family_member: bool) -> bool {
    !(family_member && at_its_limit(error))
}

impl Engine {
    /// The plans this person is signed in to and can use now, never anyone else's.
    pub async fn my_plans(&self) -> Vec<SubscriptionAgentInfo> {
        self.subscription_agents().await
    }

    /// [`Self::my_plans`] from the last look, without waiting. `None`: nothing is known yet.
    pub fn my_plans_now(self: &Arc<Self>) -> Option<Vec<SubscriptionAgentInfo>> {
        self.cached_plans()
    }

    /// `GET /v1/plans`: every plan Kip can use, and where each stands for this person.
    pub async fn plans(&self) -> Result<Value, ApiError> {
        let rows = self
            .plan_rows()
            .await
            .ok_or_else(|| ApiError::new(503, crate::engine::AGENTS_DOWN))?;
        self.note_has_plan(rows.iter().any(|r| r.signed_in));
        let ended = self.ended_plans();
        let plans: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.id,
                    "name": config::subscription_provider_label(&row.id),
                    "alias": format!("agent/{}", row.id),
                    "signed_in": row.signed_in,
                    "state": state(row, ended.contains(&row.id)),
                })
            })
            .collect();
        Ok(json!({"person": spaces::this_person(), "plans": plans}))
    }

    /// `GET /v1/plans/{id}/sign-in`: whether this person is signed in, and a sign-in under way.
    pub async fn plan_sign_in(&self, id: &str) -> Result<Value, ApiError> {
        let plan = known(id)?;
        let v = self.coding_agent_sign_in(plan).await?;
        self.sign_in_view(plan, &v).await
    }

    /// `POST /v1/plans/{id}/sign-in`: `{}` starts one, or shows the one under way.
    /// `{"code": "…"}` hands over the code from the service's page.
    pub async fn start_plan_sign_in(&self, id: &str, body: &Value) -> Result<Value, ApiError> {
        let plan = known(id)?;
        let only_code = body
            .as_object()
            .is_some_and(|b| b.keys().all(|k| k == "code"));
        if !only_code {
            return Err(ApiError::new(
                400,
                "send nothing to start, or `code` with the code from the page",
            ));
        }
        let mut forward = json!({"method": method(plan)});
        if !body["code"].is_null() {
            forward["code"] = body["code"].clone();
        }
        let v = self.sign_in_coding_agent(plan, &forward).await?;
        if v.get("subscription_signed_in").is_none() && v.get("methods").is_none() {
            // Grok's answer to a start has the sign-in alone.
            let mut now = self.coding_agent_sign_in(plan).await?;
            if now["account"].is_null() {
                now["account"] = v["account"].clone();
            }
            return self.sign_in_view(plan, &now).await;
        }
        self.sign_in_view(plan, &v).await
    }

    /// `DELETE /v1/plans/{id}/sign-in`: signs this person out of their own plan.
    /// `?cancel_only=true` stops a sign-in under way and keeps the one already saved.
    pub async fn end_plan_sign_in(&self, id: &str, cancel_only: bool) -> Result<Value, ApiError> {
        let plan = known(id)?;
        if cancel_only && plan == "grok" {
            // exeat has no way to stop only Grok's, which would sign it out. It ends by itself.
            let v = self.coding_agent_sign_in(plan).await?;
            if signed_in(plan, &v) {
                return self.sign_in_view(plan, &v).await;
            }
        }
        self.sign_out_coding_agent(plan, &method(plan), cancel_only && plan != "grok")
            .await?;
        if !cancel_only {
            self.set_ended(plan, false)?;
            if self.chats_on(plan) {
                settings::set_default_with_source(&self.paths, None, None)
                    .map_err(|e| ApiError::new(500, e))?;
            }
            self.plans_changed().await?;
        }
        let v = self.coding_agent_sign_in(plan).await?;
        self.sign_in_view(plan, &v).await
    }

    async fn sign_in_view(&self, plan: &str, v: &Value) -> Result<Value, ApiError> {
        let signed = signed_in(plan, v);
        let progress = progress(&v["account"]);
        match progress["state"].as_str() {
            Some("starting" | "waiting") => self.note_plan_sign_in(plan),
            Some("done") if signed && self.plan_sign_in_noted(plan) => {
                self.set_ended(plan, false)?;
                self.plans_changed().await?;
            }
            _ => {}
        }
        Ok(json!({
            "id": plan,
            "name": config::subscription_provider_label(plan),
            "signed_in": signed,
            "sign_in": progress,
        }))
    }

    /// A family member signed in to a plan, or out of one. Their Kip answers with the family's
    /// key as before and uses the plan for jobs that suit it; with nothing else to answer with,
    /// the plan answers everything (`family_models`). The owner's default is theirs to pick.
    async fn plans_changed(&self) -> Result<(), ApiError> {
        if !spaces::is_member() {
            return Ok(());
        }
        self.invalidate_exeat_cache();
        let any = !self.my_plans().await.is_empty();
        self.note_has_plan(any);
        // Kip's apps hear the model in effect, whether or not that one can answer.
        self.default_changed().await.map(|_| ())
    }

    fn note_has_plan(&self, has: bool) {
        if !spaces::is_member() || has_plan(&settings::settings_path(&self.paths)) == has {
            return;
        }
        if let Err(e) = settings::write_value(&self.paths, HAS_PLAN, has.then(|| json!(true))) {
            eprintln!("planloopd: couldn't note whether there is a plan: {e}");
        }
    }

    /// `POST /v1/plans/{id}/tool`: adds what a plan signs in with to the Mac, when it isn't there
    /// yet. exeat ships a fixed list, which anyone here may add from; Grok's needs a copy on the
    /// Mac itself, which only the person who set Kip up can add. `GET /v1/plans` shows when it's
    /// done.
    pub async fn add_plan_tool(&self, id: &str) -> Result<Value, ApiError> {
        let plan = known(id)?;
        if plan == "grok" {
            return Err(ApiError::new(
                409,
                "Grok has to be added in Kip on the Mac, in Settings under Coding.",
            ));
        }
        self.add_coding_agent(&json!({"id": plan})).await?;
        self.invalidate_exeat_cache();
        Ok(json!({"id": plan, "state": "adding"}))
    }

    /// The plans whose tool said that the sign-in ended.
    pub(crate) fn ended_plans(&self) -> BTreeSet<String> {
        settings::read_value(&self.paths, ENDED)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect()
    }

    /// Notes that `plan`'s sign-in ended, or that it works. While it has ended Kip hands it no
    /// jobs, so the person hears of it once.
    pub(crate) fn set_ended(&self, plan: &str, ended: bool) -> Result<(), ApiError> {
        let mut all = self.ended_plans();
        let changed = if ended {
            all.insert(plan.to_string())
        } else {
            all.remove(plan)
        };
        if !changed {
            return Ok(());
        }
        let value = (!all.is_empty()).then(|| json!(all));
        settings::write_value(&self.paths, ENDED, value).map_err(|e| ApiError::new(500, e))
    }

    /// Whether to offer this person a plan of their own when a job would suit one: a family
    /// member who hasn't answered yet. The owner was asked the first time Kip opened.
    pub(crate) fn may_offer_a_plan(&self) -> bool {
        spaces::is_member()
            && settings::read_value(&self.paths, OFFER_ANSWERED).as_bool() != Some(true)
    }

    /// `POST /v1/plans/offer/dismiss`: they answered the offer, on every device and for good.
    pub fn answer_plan_offer(&self) -> Result<Value, ApiError> {
        settings::write_value(&self.paths, OFFER_ANSWERED, Some(json!(true)))
            .map_err(|e| ApiError::new(500, e))?;
        self.emit("", "", json!({"type": "plans.offer_answered"}));
        Ok(json!({"answered": true}))
    }

    /// Whether the default model this person picked is on `plan`.
    fn chats_on(&self, plan: &str) -> bool {
        settings::plan_choice(&settings::settings_path(&self.paths))
            .as_deref()
            .and_then(config::parse_subscription_model_alias)
            .is_some_and(|(agent, _)| agent == plan)
    }

    /// Someone left the family: their sign-ins are removed from this Mac. For the owner's
    /// planloopd. With no exeat on this Mac, or one from before people had their own, there are
    /// none.
    pub(crate) async fn forget_plans_of(&self, person: &str) -> Result<(), ApiError> {
        let failed = || {
            ApiError::new(
                503,
                "Their sign-ins couldn't be removed from this Mac just now. Try again in a moment.",
            )
        };
        let Some(client) = crate::exeat::socket_path()
            .filter(|p| p.exists())
            .and_then(|_| crate::exeat::Client::from_env())
        else {
            return Ok(());
        };
        let r = client
            .request("DELETE", &format!("/v1/people/{person}"), None)
            .await
            .map_err(|_| failed())?;
        if r.ok() || r.status == 404 {
            return Ok(());
        }
        eprintln!("planloopd: exeat kept {person}'s sign-ins: {}", r.error());
        Err(failed())
    }
}

/// Whether the person whose `settings.json` this is has a plan of their own.
pub(crate) fn has_plan(file: &std::path::Path) -> bool {
    settings::read_value_in(file, HAS_PLAN).as_bool() == Some(true)
}

/// Whether exeat's sign-in answer says the account itself is signed in. For the owner's Grok
/// only its method says so.
fn signed_in(plan: &str, v: &Value) -> bool {
    v["subscription_signed_in"].as_bool().unwrap_or_else(|| {
        let id = method(plan);
        v["methods"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["id"] == json!(id) && m["signed_in"] == json!(true))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_kinds_of_sign_in_read_the_same() {
        // Claude and Google AI: open a page, bring its code back.
        assert_eq!(
            progress(
                &json!({"status": "needs_code", "url": "https://claude.ai/x", "user_code": null,
                "needs_code": true, "error": null})
            ),
            json!({"state": "waiting", "url": "https://claude.ai/x", "show_code": null,
                "paste_code": true, "expires_in": null, "error": null})
        );
        // ChatGPT: type this code on the page.
        assert_eq!(
            progress(
                &json!({"status": "pending", "url": "https://auth.openai.com/codex/device",
                "user_code": "WXYZ-1234", "needs_code": false, "error": null})
            ),
            json!({"state": "waiting", "url": "https://auth.openai.com/codex/device",
                "show_code": "WXYZ-1234", "paste_code": false, "expires_in": null, "error": null})
        );
        // Grok, in exeat's other shape.
        let grok = progress(
            &json!({"state": "waiting", "url": "https://accounts.x.ai/d", "code": "AB-12"}),
        );
        assert_eq!(
            (&grok["state"], &grok["show_code"]),
            (&json!("waiting"), &json!("AB-12"))
        );
        assert_eq!(progress(&json!({"state": "signed-in"}))["state"], "done");
        assert_eq!(progress(&json!({"state": "starting"}))["state"], "starting");
        assert_eq!(progress(&json!({"status": "whatever"}))["state"], "failed");
        assert_eq!(progress(&Value::Null), Value::Null);
    }

    #[test]
    fn a_plan_says_the_one_thing_in_its_way() {
        let row = |signed_in, installed, building, can_sign_in| PlanRow {
            id: "claude".into(),
            signed_in,
            installed,
            building,
            can_sign_in,
        };
        assert_eq!(state(&row(true, Some(true), false, true), false), "ready");
        assert_eq!(
            state(&row(false, Some(true), false, true), false),
            "sign_in"
        );
        assert_eq!(state(&row(false, None, false, true), false), "sign_in");
        assert_eq!(state(&row(false, Some(false), true, true), false), "adding");
        assert_eq!(
            state(&row(true, Some(false), false, true), false),
            "not_added"
        );
        assert_eq!(
            state(&row(false, Some(true), false, false), false),
            "unavailable"
        );
    }
}
