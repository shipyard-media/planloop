//! What Kip may reach beside the sandbox settings a Mac started with (planloop#171, kip#222).
//!
//! A Mac set up by an earlier Kip, or by hand, has settings that don't know the services Kip
//! learned about since. exeat keeps what the person allowed beside that file (`/v1/access`,
//! exeat#81), so the file is never changed. planloopd adds to it only on the person's word: a
//! key they save for a service allows that service, and Update in Kip's Doctor brings the rest
//! up to date. A service the file denies stays out, and the Doctor says so.
//!
//! The choice for new websites, ask about each or open any, is kept in the same place.

use serde_json::{json, Value};

use crate::engine::{ApiError, Engine};
use crate::exeat;
use crate::web_search::Provider as Search;

/// The services whose keys bring models, and the families the agent may ask each for: every one
/// the model picker offers. OpenRouter names a model after its maker (`anthropic/claude-…`).
const MODELS: &[(&str, &[&str])] = &[
    ("anthropic", &["claude-*"]),
    ("openai", &["gpt-*", "o1*", "o3*", "o4*"]),
    ("xai", &["grok-*"]),
    (
        "groq",
        &[
            "llama-*",
            "groq/*",
            "qwen/*",
            "meta-llama/*",
            "openai/gpt-oss-*",
            "moonshotai/*",
        ],
    ),
    (
        "openrouter",
        &[
            "anthropic/*",
            "openai/*",
            "x-ai/*",
            "google/*",
            "qwen/*",
            "meta-llama/*",
            "deepseek/*",
            "mistralai/*",
            "moonshotai/*",
        ],
    ),
    ("gemini", &["gemini-*"]),
];

/// The accounts and connectors Kip offers whether or not a key is saved.
const CONNECTIONS: &[&str] = &["github", "google", "mcp"];

/// Why a service couldn't be allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The person's own settings file denies it.
    Blocked,
    /// This Kip belongs to a family member: only the owner's can.
    NotOwner,
    /// exeat is too old to keep this beside the file, its file has no rule for planloopd, or
    /// it isn't answering.
    CantChange,
}

fn list(v: &Value) -> Vec<&str> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Whether one of the globs in `have` covers everything `glob` does.
fn covered(glob: &str, have: &[&str]) -> bool {
    have.iter().any(|h| {
        *h == glob
            || h.strip_suffix('*')
                .is_some_and(|start| !start.contains(['*', '?']) && glob.starts_with(start))
    })
}

/// The families `service` brings; none for a service without models.
fn models_of(service: &str) -> &'static [&'static str] {
    MODELS
        .iter()
        .find(|(id, _)| *id == service)
        .map_or(&[], |(_, models)| models)
}

/// Whether the families `service` brings cover `model`, so that a Mac set up by Kip allows it.
pub fn families_cover(service: &str, model: &str) -> bool {
    covered(model, models_of(service))
}

/// The families of the services in `saved` that `have` leaves out. A list the person narrowed
/// stays narrow for a service they have no key for.
fn missing_models(saved: &[String], have: &[&str]) -> Vec<&'static str> {
    let mut out: Vec<&str> = Vec::new();
    for m in saved.iter().flat_map(|id| models_of(id)) {
        if !covered(m, have) && !out.contains(m) {
            out.push(m);
        }
    }
    out
}

/// What Update would allow, from exeat's `GET /v1/access` and the services with a saved key:
/// services, model families, and the `blocked` services a person would miss.
fn outdated(access: &Value, saved: &[String]) -> (Vec<String>, Vec<&'static str>, Vec<String>) {
    let ours = &access["clients"][exeat::CLIENT];
    if ours.is_null() {
        return (vec![], vec![], vec![]);
    }
    let have = list(&ours["providers"]);
    let denied = list(&ours["blocked"]);
    let has_key = |id: &str| saved.iter().any(|s| s == id);
    let wanted = MODELS
        .iter()
        .map(|(id, _)| *id)
        .chain(Search::ALL.into_iter().map(Search::id))
        .filter(|id| has_key(id))
        .chain(CONNECTIONS.iter().copied());
    let (mut providers, mut blocked) = (Vec::new(), Vec::new());
    for id in wanted.filter(|id| !have.contains(id)) {
        if denied.contains(&id) {
            blocked.push(id.to_string());
        } else {
            providers.push(id.to_string());
        }
    }
    let models = missing_models(saved, &list(&ours["models"]));
    (providers, models, blocked)
}

/// Allows the agent `service` and the model families it brings. It applies from the next
/// request, with no restart.
pub async fn allow(client: &exeat::Client, service: &str) -> Result<(), Refused> {
    if crate::spaces::is_member() {
        return Err(Refused::NotOwner);
    }
    let r = client
        .request(
            "POST",
            &format!("/v1/access/clients/{}", exeat::CLIENT),
            Some(&json!({ "providers": [service], "models": models_of(service) })),
        )
        .await
        .map_err(|_| Refused::CantChange)?;
    if !r.ok() {
        return Err(Refused::CantChange);
    }
    if list(&r.json()["refused"]).is_empty() {
        Ok(())
    } else {
        Err(Refused::Blocked)
    }
}

/// Allows the agent one model of `service`'s, by its exact id, when nothing the Mac allows
/// covers it yet. Best effort. An id with a wildcard in it would allow more than was picked.
pub async fn allow_model(client: &exeat::Client, service: &str, model: &str) {
    if crate::spaces::is_member() || model.contains(['*', '?', '[', ']', '{', '}']) {
        return;
    }
    // An exeat too old to keep this beside the file has no such route.
    let access = match client.request("GET", "/v1/access", None).await {
        Ok(r) if r.ok() => r.json(),
        _ => return,
    };
    if covered(model, &list(&access["clients"][exeat::CLIENT]["models"])) {
        return;
    }
    let path = format!("/v1/access/clients/{}", exeat::CLIENT);
    let body = json!({ "providers": [service], "models": [model] });
    match client.request("POST", &path, Some(&body)).await {
        Ok(r) if r.ok() => {}
        Ok(r) => eprintln!("planloopd: {model} wasn't allowed: exeat said {}", r.status),
        Err(_) => eprintln!("planloopd: {model} wasn't allowed: exeat didn't answer"),
    }
}

/// After a key is saved for `service`: what it's for is allowed, where the Mac's settings
/// don't say otherwise. Best effort, since the key itself is saved: the Doctor offers or
/// explains what's left.
pub async fn allow_saved(client: &exeat::Client, service: &str) {
    if Search::from_id(service).is_some() || !models_of(service).is_empty() {
        let _ = allow(client, service).await;
    }
}

const NOT_ANSWERING: &str = "Kip's workspace isn't answering";

impl Engine {
    async fn exeat_access(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        if crate::spaces::is_member() {
            return Err(ApiError::new(
                403,
                "only the person who set up Kip can change what it may reach",
            ));
        }
        let client = exeat::Client::from_env().ok_or_else(|| ApiError::new(503, NOT_ANSWERING))?;
        let r = client
            .request(method, path, body)
            .await
            .map_err(|_| ApiError::new(503, NOT_ANSWERING))?;
        if method != "GET" {
            self.invalidate_exeat_cache();
        }
        if !r.ok() {
            return Err(ApiError::new(
                r.status,
                planloop_contract::redact_secrets(&r.error()),
            ));
        }
        Ok(r.json())
    }

    /// The services with a saved key, by name. Never a key.
    async fn saved_keys(&self) -> Vec<String> {
        let keys = self.model_keys().await.unwrap_or(Value::Null);
        keys["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|k| k["saved"] == true)
            .filter_map(|k| k["id"].as_str().map(str::to_string))
            .collect()
    }

    /// `GET /v1/access`: how new websites are treated and what an older setup still lacks.
    ///
    /// `new_sites.now` is `ask`, `open` or `block`; `chosen` is the person's choice in Kip, or
    /// null while their settings file (or nothing) decides. `update` is what the Doctor's
    /// Update would allow, `blocked` what their file denies. `supported` is false when this
    /// Mac's workspace is too old for any of it.
    pub async fn access(&self) -> Result<Value, ApiError> {
        let access = match self.exeat_access("GET", "/v1/access", None).await {
            Ok(v) => v,
            Err(e) if e.0 == 404 => return Ok(json!({ "supported": false })),
            Err(e) => return Err(e),
        };
        let (providers, models, blocked) = outdated(&access, &self.saved_keys().await);
        Ok(json!({
            "supported": true,
            "new_sites": {
                "now": access["new_sites"]["now"],
                "chosen": access["new_sites"]["chosen"],
            },
            "update": { "providers": providers, "models": !models.is_empty() },
            "blocked": blocked,
        }))
    }

    /// `PUT /v1/access/new-sites` `{"choice": "ask" | "open"}`, from Kip on the owner's Mac.
    pub async fn set_new_sites(&self, body: &Value) -> Result<Value, ApiError> {
        let choice = body["choice"]
            .as_str()
            .filter(|c| matches!(*c, "ask" | "open"))
            .ok_or_else(|| ApiError::new(400, "`choice` is ask or open"))?;
        self.exeat_access(
            "PUT",
            "/v1/access/new-sites",
            Some(&json!({ "choice": choice })),
        )
        .await?;
        self.access().await
    }

    /// `POST /v1/access/update`, from Kip on the owner's Mac: allows everything `update` in
    /// `GET /v1/access` names.
    pub async fn update_access(&self) -> Result<Value, ApiError> {
        let access = self.exeat_access("GET", "/v1/access", None).await?;
        let (providers, models, _) = outdated(&access, &self.saved_keys().await);
        if !providers.is_empty() || !models.is_empty() {
            self.exeat_access(
                "POST",
                &format!("/v1/access/clients/{}", exeat::CLIENT),
                Some(&json!({ "providers": providers, "models": models })),
            )
            .await?;
        }
        self.access().await
    }

    /// Whether a search would work now, and if not why, for `GET /v1/web-search`: `on`,
    /// `no_key`, `key_refused`, `blocked` or `unavailable`. A service that isn't allowed yet
    /// counts as on: the next search allows it.
    pub(crate) async fn web_search_state(&self, service: Search) -> &'static str {
        let id = service.id();
        let Some(client) = exeat::Client::from_env() else {
            return "unavailable";
        };
        let health = match client.request("GET", "/v1/health", None).await {
            Ok(r) if r.ok() => r.json(),
            _ => return "unavailable",
        };
        let allowed = health["egress"]["clients"][exeat::CLIENT]
            .as_array()
            .is_none_or(|a| a.iter().any(|p| p == id));
        let has_key = list(&health["egress"]["providers"]).contains(&id);
        // Keys and settings are the owner's: a family member's Kip goes by what is served.
        if crate::spaces::is_member() {
            return match (has_key, allowed) {
                (false, _) => "no_key",
                (true, false) => "blocked",
                (true, true) => "on",
            };
        }
        let keys = self.model_keys().await.unwrap_or(Value::Null);
        let row = keys["keys"]
            .as_array()
            .and_then(|rows| rows.iter().find(|k| k["id"] == id));
        match row {
            Some(k) if k["saved"] == false => return "no_key",
            Some(k) if k["usable"] == false => return "key_refused",
            None if !has_key => return "no_key",
            _ => {}
        }
        if allowed {
            return "on";
        }
        match self.exeat_access("GET", "/v1/access", None).await {
            Ok(a) if !list(&a["clients"][exeat::CLIENT]["blocked"]).contains(&id) => "on",
            _ => "blocked",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(providers: &[&str], models: &[&str], blocked: &[&str]) -> Value {
        json!({"clients": {"planloopd": {"providers": providers, "models": models, "blocked": blocked}}})
    }

    #[test]
    fn an_update_names_what_a_saved_key_or_a_connection_needs() {
        let saved = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A hand-written file from before search, GitHub and OpenRouter's Claude.
        let old = access(
            &["anthropic", "openrouter"],
            &["claude-*", "qwen/*"],
            &["exa"],
        );
        let (providers, models, blocked) = outdated(&old, &saved(&["openrouter", "tavily", "exa"]));
        assert_eq!(providers, ["tavily", "github", "google", "mcp"]);
        // Only the families of a service with a key, and not one it already has.
        assert!(models.contains(&"anthropic/*") && !models.contains(&"qwen/*"));
        assert!(!models.contains(&"gpt-*"), "{models:?}");
        assert_eq!(blocked, ["exa"]);
        // No key saved: no models and no search to miss.
        let (providers, models, blocked) = outdated(&old, &[]);
        assert_eq!(providers, CONNECTIONS);
        assert!(models.is_empty() && blocked.is_empty());
        // Up to date, in the file's own words or wider ones.
        let all: Vec<&str> = MODELS
            .iter()
            .map(|(id, _)| *id)
            .chain(["tavily", "exa", "brave"])
            .chain(CONNECTIONS.iter().copied())
            .collect();
        let every = saved(&all);
        let families: Vec<&str> = MODELS.iter().flat_map(|(_, m)| m.iter().copied()).collect();
        for list in [&families[..], &["*"]] {
            assert_eq!(
                outdated(&access(&all, list, &[]), &every),
                (vec![], vec![], vec![])
            );
        }
        // No rule for the agent at all: nothing to add to.
        assert_eq!(
            outdated(&json!({"clients": {}}), &every),
            (vec![], vec![], vec![])
        );
    }

    #[test]
    fn a_wider_glob_covers_a_narrower_one() {
        assert!(covered("openai/*", &["openai/*"]));
        assert!(covered("openai/gpt-oss-*", &["openai/*"]));
        assert!(!covered("openai/*", &["openai/gpt-oss-*"]));
        assert!(covered("claude-*", &["*"]));
        assert!(!covered("claude-*", &["claude-haiku-*", "?laude-*"]));
    }
}
