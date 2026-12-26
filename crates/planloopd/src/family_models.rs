//! The model a family member's Kip answers with (kip#202).
//!
//! A plan is only for the person who signed in to it. A family member with one of their own
//! (`plans`) uses it for jobs that suit it, like code (`right_model`), and answers quick
//! questions with a model behind one of the household's keys, as everyone else does. The owner's `config.yaml` names a local model by default, and on most Macs
//! nothing serves it: left at that, someone just added would write a first message to a model
//! that isn't there. So the default of a family member's space is, in order:
//!
//! 0. a model on their own plan, when they picked one, until they sign out
//! 1. what was picked for them, or by them, while a saved key or a local model serves it
//! 2. the owner's own Default Model, when it isn't from a plan and can answer
//! 3. `config.yaml`'s default, when a saved key serves it
//! 4. an everyday model from the first service with a key
//! 5. `config.yaml`'s default, with no key saved: a local model, if one runs
//! 6. their own plan, when none of these can answer

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{self, Config};
use crate::engine::{ApiError, Engine};
use crate::{model, settings, spaces};

/// Which service's key a family member uses when several are saved and nothing was picked.
const SERVICE_ORDER: &[&str] = &["openrouter", "anthropic", "openai", "gemini", "xai", "groq"];

/// How long a local model server gets to say what it serves.
const LOCAL_PROBE: Duration = Duration::from_millis(800);

/// A capable model of a service's that isn't its dearest: the first in `ids`, which services
/// list newest first, else simply the first.
fn everyday_model(provider: &str, ids: &[String]) -> Option<String> {
    let wanted = match provider {
        "openrouter" => "anthropic/claude-sonnet",
        "anthropic" => "claude-sonnet",
        "openai" => "gpt-5",
        "gemini" => "flash",
        "xai" => "grok-4",
        "groq" => "gpt-oss",
        _ => "",
    };
    ids.iter()
        .find(|id| id.contains(wanted))
        .or_else(|| ids.first())
        .cloned()
}

/// Whether `alias` is reached with a saved key.
fn uses_a_key(cfg: &Config, alias: &str) -> Option<String> {
    match cfg.models.aliases.get(alias) {
        Some(a) => a.egress_provider().map(str::to_string),
        None if config::parse_subscription_model_alias(alias).is_some() => None,
        None => config::parse_discovered_alias(alias).map(|(p, _)| p.to_string()),
    }
}

impl Engine {
    /// The default model of the person this planloopd serves.
    pub(crate) async fn default_alias(&self, cfg: &Config, egress: &[String]) -> String {
        match spaces::owner_config() {
            Some(owner) => {
                if let Some(a) = settings::plan_choice(&settings::settings_path(&self.paths)) {
                    return a;
                }
                let shared = self
                    .member_default(
                        cfg,
                        Some(&settings::settings_path(&self.paths)),
                        &owner.with_file_name("settings.json"),
                        egress,
                    )
                    .await;
                if shared_model_answers(cfg, &shared, egress).await {
                    return shared;
                }
                match self.my_plans().await.first() {
                    Some(plan) => format!("agent/{}", plan.id),
                    None => shared,
                }
            }
            None => settings::effective_default_for_egress(&self.paths, cfg, egress),
        }
    }

    /// A model that answers without a plan: what someone with none of their own gets, when it can
    /// answer. For whoever this planloopd serves.
    pub(crate) async fn model_without_a_plan(
        &self,
        cfg: &Config,
        egress: &[String],
    ) -> Option<String> {
        let mine = settings::settings_path(&self.paths);
        let (member, owner) = match spaces::owner_config() {
            Some(c) => (Some(mine.as_path()), c.with_file_name("settings.json")),
            None => (None, mine.clone()),
        };
        let alias = self.member_default(cfg, member, &owner, egress).await;
        shared_model_answers(cfg, &alias, egress)
            .await
            .then_some(alias)
    }

    /// See the module's list. `member` is their `settings.json`, and `owner` the owner's.
    async fn member_default(
        &self,
        cfg: &Config,
        member: Option<&Path>,
        owner: &Path,
        egress: &[String],
    ) -> String {
        if let Some(a) = member.and_then(|f| settings::family_choice(f, cfg, egress)) {
            return a;
        }
        if let Some(a) = settings::family_choice(owner, cfg, egress) {
            if uses_a_key(cfg, &a).is_some() || local_model_answers(cfg, &a).await {
                return a;
            }
        }
        let configured = &cfg.models.default;
        if uses_a_key(cfg, configured).is_some_and(|p| egress.contains(&p)) {
            return configured.clone();
        }
        match self.key_model(egress).await {
            Some(a) => a,
            None => configured.clone(),
        }
    }

    /// An everyday model from the first service with a key: `openrouter/anthropic/claude-sonnet-5`.
    pub(crate) async fn key_model(&self, egress: &[String]) -> Option<String> {
        let mut services: Vec<String> = SERVICE_ORDER
            .iter()
            .filter(|s| egress.iter().any(|e| e == *s))
            .map(|s| s.to_string())
            .collect();
        services.extend(
            egress
                .iter()
                .filter(|e| !SERVICE_ORDER.contains(&e.as_str()))
                .cloned(),
        );
        for service in services {
            let list = self
                .recent_egress_model_lists(std::slice::from_ref(&service))
                .await
                .pop()
                .map(|(_, r)| r);
            let ids = match &list {
                Some(Ok(ids)) => Some(ids.as_slice()),
                Some(Err(e)) if e.is_denied() => continue,
                _ => None,
            };
            let models = model::curated_provider_models(&service, ids);
            if let Some(m) = everyday_model(&service, &models) {
                return Some(format!("{service}/{m}"));
            }
        }
        None
    }

    /// The models the people `ids` get, in their order, and the one someone added now would:
    /// `{alias, name, provider, provider_name, can_chat}`. For the owner's planloopd.
    pub(crate) async fn family_models(&self, ids: &[&str]) -> (Vec<Value>, Value) {
        let Ok(cfg) = self.load_config() else {
            let none = json!({"alias": null, "can_chat": false});
            return (vec![none.clone(); ids.len()], none);
        };
        let egress = self.egress_providers(&cfg).await;
        let mut each = Vec::with_capacity(ids.len());
        for id in ids {
            each.push(self.family_model(&cfg, Some(id), &egress).await);
        }
        let new_person = self.family_model(&cfg, None, &egress).await;
        (each, new_person)
    }

    async fn family_model(&self, cfg: &Config, id: Option<&str>, egress: &[String]) -> Value {
        let member = id.map(|id| settings::settings_path(&spaces::member_paths(&self.paths, id)));
        // Which plan is theirs to know.
        let own_plan = member.as_deref().is_some_and(crate::plans::has_plan);
        let only_theirs = json!({"alias": null, "can_chat": true, "own_plan": true});
        if own_plan && member.as_deref().and_then(settings::plan_choice).is_some() {
            return only_theirs;
        }
        let alias = self
            .member_default(
                cfg,
                member.as_deref(),
                &settings::settings_path(&self.paths),
                egress,
            )
            .await;
        if !shared_model_answers(cfg, &alias, egress).await {
            return if own_plan {
                only_theirs
            } else {
                json!({"alias": null, "can_chat": false})
            };
        }
        let service = uses_a_key(cfg, &alias);
        let shown = match (cfg.models.aliases.get(&alias), &service) {
            (Some(a), _) => a.clone(),
            (None, Some(p)) => config::Alias::discovered(p, &alias[p.len() + 1..]),
            (None, None) => return json!({"alias": null, "can_chat": false}),
        };
        json!({
            "alias": alias,
            "name": settings::display_name(&shown),
            "provider": service,
            "provider_name": settings::provider_label(&shown),
            "can_chat": true,
            "own_plan": own_plan,
        })
    }

    /// Whether `person`'s Kip has a model to answer with, without asking any service for its
    /// list. For the owner's planloopd.
    pub(crate) async fn family_can_chat(&self, person: &str) -> bool {
        let Ok(cfg) = self.load_config() else {
            return false;
        };
        let member = settings::settings_path(&spaces::member_paths(&self.paths, person));
        if crate::plans::has_plan(&member) {
            return true;
        }
        if !self.egress_providers(&cfg).await.is_empty() {
            return true;
        }
        let alias = self
            .member_default(
                &cfg,
                Some(&member),
                &settings::settings_path(&self.paths),
                &[],
            )
            .await;
        local_model_answers(&cfg, &alias).await
    }

    /// Checks that a family member can use `alias`, and gives its source for `settings.json`.
    pub(crate) async fn family_choosable(&self, alias: &str) -> Result<&'static str, ApiError> {
        if config::parse_subscription_model_alias(alias).is_some() {
            return Err(ApiError::new(
                409,
                "A plan is only for the person who signed in to it. Pick a model that uses an API key.",
            ));
        }
        self.choosable(alias).await
    }

    /// Stores the default model in `person`'s own settings, where a choice of theirs goes too.
    pub(crate) fn set_family_model(
        &self,
        person: &str,
        model: Option<(&str, &str)>,
    ) -> Result<(), ApiError> {
        let paths = spaces::member_paths(&self.paths, person);
        let file = settings::settings_path(&paths);
        if crate::plans::has_plan(&file) && settings::plan_choice(&file).is_some() {
            return Err(ApiError::new(
                409,
                "Their Kip answers with a plan of their own. Only they can change that.",
            ));
        }
        spaces::prepare(&paths)
            .and_then(|()| {
                settings::set_default_with_source(&paths, model.map(|m| m.0), model.map(|m| m.1))
            })
            .map_err(|e| ApiError::new(500, e))
    }
}

/// Whether `alias` can answer without a plan: its key is saved, or its local server runs.
async fn shared_model_answers(cfg: &Config, alias: &str, egress: &[String]) -> bool {
    match uses_a_key(cfg, alias) {
        Some(p) => egress.contains(&p),
        None => local_model_answers(cfg, alias).await,
    }
}

/// Whether a local model server runs and has `alias`'s model. Kip's own config names one on
/// every Mac, so only an answer counts.
pub(crate) async fn local_model_answers(cfg: &Config, alias: &str) -> bool {
    let Some(a) = cfg.models.aliases.get(alias).filter(|a| a.is_local()) else {
        return false;
    };
    let list = local_server_models(&a.base_url).await.unwrap_or_default();
    list["data"].as_array().is_some_and(|models| {
        models
            .iter()
            .any(|m| m["id"].as_str() == Some(a.model.as_str()))
    })
}

/// What the model server at `base_url` on this Mac lists, `null` when it answers with something
/// else, and `None` when nothing answers there.
async fn local_server_models(base_url: &str) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(LOCAL_PROBE)
        .no_proxy()
        .build()
        .ok()?;
    let resp = client
        .get(format!("{}/models", base_url.trim_end_matches('/')))
        .send()
        .await
        .ok()?;
    Some(resp.json().await.unwrap_or(Value::Null))
}

/// The addresses on this Mac, of those `cfg` names, where a model server answers. All are asked
/// at once.
pub(crate) async fn local_servers_up(cfg: &Config) -> std::collections::HashSet<String> {
    let urls: std::collections::BTreeSet<&str> = cfg
        .models
        .aliases
        .values()
        .filter(|a| a.is_local())
        .map(|a| a.base_url.as_str())
        .collect();
    let asked = urls.into_iter().map(|url| async move {
        local_server_models(url)
            .await
            .is_some()
            .then(|| url.to_string())
    });
    futures_util::future::join_all(asked)
        .await
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_everyday_model_is_neither_the_dearest_nor_missing() {
        assert_eq!(
            everyday_model(
                "openrouter",
                &ids(&[
                    "anthropic/claude-opus-5",
                    "anthropic/claude-sonnet-5",
                    "anthropic/claude-sonnet-4.5"
                ])
            )
            .as_deref(),
            Some("anthropic/claude-sonnet-5")
        );
        assert_eq!(
            everyday_model("gemini", &ids(&["gemini-3-pro", "gemini-3-flash"])).as_deref(),
            Some("gemini-3-flash")
        );
        assert_eq!(
            everyday_model("openai", &ids(&["o9"])).as_deref(),
            Some("o9")
        );
        assert_eq!(
            everyday_model("mystery", &ids(&["a", "b"])).as_deref(),
            Some("a")
        );
        assert_eq!(everyday_model("openai", &[]), None);
    }
}
