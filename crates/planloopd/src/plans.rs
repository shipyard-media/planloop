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

use std::sync::Arc;

use serde_json::{json, Value};

use crate::config;
use crate::engine::{ApiError, Engine};
use crate::exeat::{PlanRow, SubscriptionAgentInfo};
use crate::{settings, spaces};

/// In a family member's `settings.json`: the default model they had before their plan.
const BEFORE_PLAN: &str = "default_before_plan";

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
/// - `sign_in`: this person can sign in now
/// - `adding`: its tool is being added to the Mac
/// - `not_added`: its tool isn't on the Mac, which only the person who set Kip up can change
/// - `unavailable`: it can't be signed in to on this Mac
fn state(row: &PlanRow) -> &'static str {
    match row.installed {
        Some(false) if row.building => "adding",
        Some(false) => "not_added",
        _ if row.signed_in => "ready",
        _ if row.can_sign_in => "sign_in",
        _ => "unavailable",
    }
}

/// A sign-in under way in one shape, whichever service it is with:
/// `{state, url, show_code, paste_code, error}`. `state` is `starting`, `waiting` (open `url`),
/// `done`, `failed` or `cancelled`. `show_code` is a code to type on the service's page, and
/// `paste_code` says the page shows one to bring back here.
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
        "error": text(&["error"]),
    })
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
        let plans: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.id,
                    "name": config::subscription_provider_label(&row.id),
                    "alias": format!("agent/{}", row.id),
                    "signed_in": row.signed_in,
                    "state": state(row),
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
        if !cancel_only && self.chats_on(plan) {
            self.back_from_plan().await?;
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
                self.use_new_plan(plan).await?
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

    /// A family member who just signed in to a plan chats on it from the next message: that is
    /// what they signed in for, and until then they were using the family's key. The owner's
    /// default is theirs to pick, as before.
    async fn use_new_plan(&self, plan: &str) -> Result<(), ApiError> {
        if !spaces::is_member()
            || settings::plan_choice(&settings::settings_path(&self.paths)).is_some()
        {
            return Ok(());
        }
        let before = json!({
            "alias": settings::stored_default(&self.paths),
            "source": settings::stored_default_source(&self.paths),
        });
        settings::write_value(&self.paths, BEFORE_PLAN, Some(before))
            .map_err(|e| ApiError::new(500, e))?;
        self.invalidate_exeat_cache();
        self.set_default_model(Some(&format!("agent/{plan}")))
            .await
            .map(|_| ())
    }

    /// Signed out of the plan they chat on: back to the model they had before it.
    async fn back_from_plan(&self) -> Result<(), ApiError> {
        let before = settings::read_value(&self.paths, BEFORE_PLAN);
        settings::write_value(&self.paths, BEFORE_PLAN, None)
            .and_then(|()| {
                settings::set_default_with_source(
                    &self.paths,
                    before["alias"].as_str(),
                    before["source"].as_str(),
                )
            })
            .map_err(|e| ApiError::new(500, e))?;
        // Kip's apps hear the model in effect, whether or not that one can still answer.
        self.default_changed().await.map(|_| ())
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
                "paste_code": true, "error": null})
        );
        // ChatGPT: type this code on the page.
        assert_eq!(
            progress(
                &json!({"status": "pending", "url": "https://auth.openai.com/codex/device",
                "user_code": "WXYZ-1234", "needs_code": false, "error": null})
            ),
            json!({"state": "waiting", "url": "https://auth.openai.com/codex/device",
                "show_code": "WXYZ-1234", "paste_code": false, "error": null})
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
        assert_eq!(state(&row(true, Some(true), false, true)), "ready");
        assert_eq!(state(&row(false, Some(true), false, true)), "sign_in");
        assert_eq!(state(&row(false, None, false, true)), "sign_in");
        assert_eq!(state(&row(false, Some(false), true, true)), "adding");
        assert_eq!(state(&row(true, Some(false), false, true)), "not_added");
        assert_eq!(state(&row(false, Some(true), false, false)), "unavailable");
    }
}
