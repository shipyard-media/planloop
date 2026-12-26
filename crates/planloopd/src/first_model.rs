//! The first model on a new Mac (kip#184).
//!
//! The config.yaml Kip writes names a local model, and on most Macs nothing serves it. Someone
//! who signed in to a plan, or saved a key, would still write their first message to a model that
//! isn't there. So the first plan or key that's ready becomes the Default Model, saved in
//! `settings.json` as if they had picked it.
//!
//! It happens once, and only while nobody has chosen anything: never over a model picked in an
//! app, never over a config.yaml someone changed, and never once the local model has answered on
//! this Mac. Someone who runs a local model may do it to keep their words at home, and stopping
//! it for a while must not send them elsewhere.

use serde_json::json;

use crate::config::{self, Config};
use crate::engine::{subscription_models_for, Engine};
use crate::{exeat, family_models, settings, spaces};

/// The model in the config.yaml Kip and `planloop init` write.
const STARTER_MODEL: &str = "qwen2.5-coder:7b";
const STARTER_URL: &str = "http://127.0.0.1:11434/v1";

/// Which plan answers when several are signed in: the order Settings lists them in.
const PLAN_ORDER: &[&str] = &["claude", "codex", "grok", "agy"];

/// `settings.json`: the starter model has answered on this Mac.
const STARTER_ANSWERS: &str = "starter_model_answers";

impl Engine {
    /// Whether the default model may still be settled by itself. Reads files only.
    pub(crate) fn first_model_is_open(&self, cfg: &Config) -> bool {
        !spaces::is_member()
            && cfg
                .models
                .aliases
                .get(&cfg.models.default)
                .is_some_and(|a| {
                    a.model == STARTER_MODEL && a.base_url.trim_end_matches('/') == STARTER_URL
                })
            && settings::stored_default(&self.paths).is_none()
            && settings::read_value(&self.paths, STARTER_ANSWERS) != json!(true)
    }

    /// Makes the first of `plans`, else a model behind a key in `egress`, the Default Model when
    /// nothing has been chosen and the starter model doesn't answer. Every app hears of it.
    pub(crate) async fn settle_first_model(
        &self,
        cfg: &Config,
        egress: &[String],
        plans: &[exeat::SubscriptionAgentInfo],
    ) {
        if !self.first_model_is_open(cfg) {
            return;
        }
        if family_models::local_model_answers(cfg, &cfg.models.default).await {
            let _ = settings::write_value(&self.paths, STARTER_ANSWERS, Some(json!(true)));
            return;
        }
        let picked = match plan_model(plans) {
            Some(alias) => Some((alias, "subscription")),
            None => self.key_model(egress).await.map(|a| (a, "discovered")),
        };
        let Some((alias, source)) = picked else {
            return;
        };
        // Someone may have picked one while the services were asked.
        if !self.first_model_is_open(cfg)
            || settings::set_default_with_source(&self.paths, Some(&alias), Some(source)).is_err()
        {
            return;
        }
        self.invalidate_config_cache();
        self.emit("", "", json!({"type": "models.default", "default": alias}));
    }
}

/// The model the first signed-in plan uses by itself.
fn plan_model(plans: &[exeat::SubscriptionAgentInfo]) -> Option<String> {
    let plan = PLAN_ORDER
        .iter()
        .find_map(|id| plans.iter().find(|p| p.id == *id))?;
    let models = subscription_models_for(plan);
    let model = models
        .iter()
        .find(|m| m.agent_default)
        .or_else(|| models.first());
    Some(match model {
        Some(m) => config::subscription_model_alias(&plan.id, &m.id),
        None => format!("agent/{}", plan.id),
    })
}
