//! The owner profile shared by all devices paired with this daemon.

use planloop_contract::redact_secrets;
use serde_json::{json, Value};

use crate::devices::{self, Caller, Device};
use crate::engine::{ApiError, Engine};
use crate::settings;

fn shared_profile(display_name: Option<&str>) -> Value {
    json!({
        "user": {"id": "usr_owner", "display_name": display_name,
                 "avatar": {"initials": null, "image_url": null}},
        "switchable": false
    })
}

fn shape(display_name: Option<&str>, device: &Device) -> Value {
    let mut profile = shared_profile(display_name);
    profile["device"] = json!({"id": device.id, "name": device.name, "admin": device.admin});
    profile
}

fn caller_profile(display_name: Option<&str>, device: Option<&Device>) -> Value {
    match device {
        Some(device) => shape(display_name, device),
        None => {
            let mut profile = shared_profile(display_name);
            profile["device"] = json!({"id": null, "name": null, "admin": true});
            profile
        }
    }
}

fn display_name(body: &Value) -> Result<Option<String>, ApiError> {
    let name = match body.get("display_name") {
        Some(Value::Null) => return Ok(None),
        Some(Value::String(name)) => name,
        _ => return Err(ApiError(400, "Provide a display name or null.".into())),
    };
    // Count the characters clean_name would keep before it applies its device-specific
    // truncation and blank-name fallback.
    let mut words = name
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|w| !w.is_empty());
    let Some(first) = words.next() else {
        return Ok(None);
    };
    let len = first.chars().count() + words.map(|w| 1 + w.chars().count()).sum::<usize>();
    if len > 64 {
        return Err(ApiError(400, "Choose a name up to 64 characters.".into()));
    }
    Ok(Some(devices::clean_name(name)))
}

/// A name for Your Name, checked and cleaned as Settings does: a string, or null to clear it.
pub(crate) fn clean_display_name(v: &Value) -> Result<Option<String>, ApiError> {
    display_name(&json!({ "display_name": v }))
}

impl Engine {
    fn profile_device(&self, caller: Option<&Caller>) -> Result<Option<Device>, ApiError> {
        let Some(caller) = caller else {
            return Ok(None);
        };
        let devices = self
            .devices
            .list()
            .map_err(|e| ApiError(500, redact_secrets(&e)))?;
        devices
            .into_iter()
            .find(|d| d.id == caller.id)
            .map(Some)
            .ok_or_else(|| ApiError(401, "Device is no longer paired.".into()))
    }

    pub async fn profile(&self, caller: Option<&Caller>) -> Result<Value, ApiError> {
        let device = self.profile_device(caller)?;
        Ok(caller_profile(
            settings::stored_display_name(&self.paths).as_deref(),
            device.as_ref(),
        ))
    }

    pub async fn set_profile(
        &self,
        caller: Option<&Caller>,
        body: &Value,
    ) -> Result<Value, ApiError> {
        let name = display_name(body)?;
        let name = name.as_deref();
        let device = self.profile_device(caller)?;
        // Publish edits in the same order they reach disk.
        let _guard = self
            .profile_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        settings::set_display_name(&self.paths, name)
            .map_err(|e| ApiError(500, redact_secrets(&e)))?;
        self.emit(
            "",
            "",
            json!({"type": "profile", "profile": shared_profile(name)}),
        );
        Ok(caller_profile(name, device.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_reports_null_name_and_never_a_token() {
        let device = serde_json::from_value(json!({"id":"dev_test","name":"Phone","admin":false,
            "created":"today","token_sha256":"private"}))
        .unwrap();
        assert_eq!(
            shape(None, &device),
            json!({
                "user":{"id":"usr_owner","display_name":null,"avatar":{"initials":null,"image_url":null}},
                "device":{"id":"dev_test","name":"Phone","admin":false},"switchable":false
            })
        );
    }

    #[test]
    fn clean_name_is_applied_and_blank_becomes_null() {
        for (input, expected) in [
            ("  Alex\n\tSmith  ", Some("Alex Smith")),
            (" \0 ", None),
            ("Device", Some("Device")),
        ] {
            assert_eq!(
                display_name(&json!({"display_name":input}))
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
        assert!(display_name(&json!({})).is_err());
        assert!(display_name(&json!({"display_name":42})).is_err());
    }

    #[test]
    fn too_long_name_is_rejected_with_plain_words() {
        let name = "🌊".repeat(64);
        assert_eq!(
            display_name(&json!({"display_name":name})).unwrap(),
            Some(name.clone())
        );
        assert_eq!(
            display_name(&json!({"display_name":format!("{name}x")})),
            Err(ApiError(400, "Choose a name up to 64 characters.".into()))
        );
    }
}
