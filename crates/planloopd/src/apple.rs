//! Apple Contacts, Apple Notes and Apple Reminders on the Mac (shipyard-media/kip#88,
//! planloop#119).
//!
//! Kip for Mac bundles a small helper, `kip-connections`, that reads and changes the person's
//! contacts, notes and reminders with macOS's own frameworks. It holds no keys and has no
//! network of its own: planloopd starts it over stdio as a `trust: host` MCP server, once per
//! connection that's on (`kip-connections mcp contacts`), the same way it starts Musterbook.
//! The exeat sandbox never reaches it.
//!
//! - Which connections are on lives in `settings.json` (`{"apple_connections": ["contacts"]}`),
//!   so any paired device can change it, and `config.yaml` is left alone. A server of the same
//!   name in `config.yaml` wins: planloopd never replaces one the person set up.
//! - macOS asks once for each (Contacts, Reminders, and controlling Notes). Kip asks for that on
//!   the Mac, in the foreground; the helper never does, and says so in plain words when access
//!   hasn't been given yet.
//! - Reads need nothing more. Every other tool on these servers waits for the person's OK,
//!   whatever `config.yaml` says ([`always_asks`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{Config, McpServer};
use crate::paths::Paths;

/// The connections, by the id used in settings, the API and as the MCP server's name.
pub const CONNECTIONS: [&str; 3] = ["contacts", "notes", "reminders"];

/// Where Kip says its helper is, when it starts planloopd.
pub const HELPER_ENV: &str = "KIP_CONNECTIONS_BIN";
/// The helper's file name, looked for on `PATH` (Kip puts `Kip.app/Contents/Helpers` there).
pub const HELPER_NAME: &str = "kip-connections";
/// The key in `settings.json`.
pub const SETTINGS_KEY: &str = "apple_connections";

/// The tools that only read. Anything else on these servers changes something.
const READ_TOOLS: [&str; 7] = [
    "contacts.search",
    "contacts.read",
    "notes.folders",
    "notes.search",
    "notes.read",
    "reminders.lists",
    "reminders.list",
];

/// How long `kip-connections status` may take.
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

pub fn is_connection(id: &str) -> bool {
    CONNECTIONS.contains(&id)
}

/// Whether a call always needs a person: every tool on the `contacts`, `notes` and
/// `reminders` servers that isn't one of the read tools. Config can tighten these to `deny`,
/// never loosen them to `allow`.
pub fn always_asks(tool: &str) -> bool {
    let server = tool.split('.').next().unwrap_or("");
    is_connection(server) && !READ_TOOLS.contains(&tool)
}

/// The connections that are on, in a fixed order, from `settings.json`. Unknown names are
/// dropped.
pub fn stored(paths: &Paths) -> Vec<String> {
    from_value(&crate::settings::read_value(paths, SETTINGS_KEY))
}

fn from_value(v: &Value) -> Vec<String> {
    let on: Vec<&str> = v
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    CONNECTIONS
        .iter()
        .filter(|c| on.contains(c))
        .map(|c| c.to_string())
        .collect()
}

/// Turns one connection on or off and returns the ones that are on.
pub fn set_enabled(paths: &Paths, id: &str, enabled: bool) -> Result<Vec<String>, String> {
    if !is_connection(id) {
        return Err(format!("there is no connection `{id}`"));
    }
    let mut on = stored(paths);
    on.retain(|c| c != id);
    if enabled {
        on.push(id.to_string());
    }
    let on = from_value(&json!(on));
    let value = (!on.is_empty()).then(|| json!(on));
    crate::settings::write_value(paths, SETTINGS_KEY, value)?;
    Ok(on)
}

/// The helper: `$KIP_CONNECTIONS_BIN` when it names a file, else `kip-connections` on `PATH`.
pub fn helper_path() -> Option<PathBuf> {
    helper_in(std::env::var_os(HELPER_ENV), std::env::var_os("PATH"))
}

fn helper_in(env_bin: Option<OsString>, path: Option<OsString>) -> Option<PathBuf> {
    if let Some(bin) = env_bin.filter(|b| !b.is_empty()) {
        let bin = PathBuf::from(bin);
        return (bin.is_absolute() && is_executable(&bin)).then_some(bin);
    }
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(HELPER_NAME))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Adds a `trust: host` server for each connection that's on, when the helper is there. A
/// server `config.yaml` already names is left as the person wrote it.
pub fn apply(cfg: &mut Config, enabled: &[String], helper: Option<&Path>) {
    let Some(helper) = helper else { return };
    for id in enabled.iter().filter(|id| is_connection(id)) {
        cfg.tools
            .mcp_servers
            .entry(id.clone())
            .or_insert_with(|| McpServer {
                command: helper.to_string_lossy().into_owned(),
                args: vec!["mcp".into(), id.clone()],
                trust: "host".into(),
                remote: None,
            });
    }
}

/// What macOS has allowed, per connection: `granted`, `denied`, `restricted`,
/// `not_determined` or `unknown`.
fn access_of(report: &Value, id: &str) -> &'static str {
    match report[id].as_str() {
        Some("granted") => "granted",
        Some("denied") => "denied",
        Some("restricted") => "restricted",
        Some("not_determined") => "not_determined",
        _ => "unknown",
    }
}

/// `GET /v1/connections/apple`: whether this Mac has the helper, and each connection's
/// on/off and access, as `{available, connections: [{id, enabled, access}], problem?}`.
pub fn view(enabled: &[String], helper_available: bool, report: Option<&Value>) -> Value {
    let empty = json!({});
    let report = report.unwrap_or(&empty);
    let connections: Vec<Value> = CONNECTIONS
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "enabled": enabled.iter().any(|e| e == id),
                "access": if helper_available { access_of(report, id) } else { "unknown" },
            })
        })
        .collect();
    let mut v = json!({"available": helper_available, "connections": connections});
    if !helper_available {
        v["problem"] = json!("Contacts, Notes and Reminders need Kip for Mac to run your agent.");
    }
    v
}

/// Asks the helper what macOS has allowed (`kip-connections status`). It never asks the
/// person: that happens in Kip on the Mac. None when it can't say in time.
pub async fn access_report(helper: &Path) -> Option<Value> {
    let mut cmd = tokio::process::Command::new(helper);
    cmd.arg("status")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(STATUS_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .filter(Value::is_object)
}

/// The status Kip shows, worked out now.
pub async fn status(paths: &Paths) -> Value {
    let helper = helper_path();
    let report = match &helper {
        Some(h) => access_report(h).await,
        None => None,
    };
    view(&stored(paths), helper.is_some(), report.as_ref())
}

/// The label the model's notes from these servers go under.
pub fn notes_label(server: &str) -> Option<&'static str> {
    match server {
        "contacts" => Some("Apple Contacts"),
        "notes" => Some("Apple Notes"),
        "reminders" => Some("Apple Reminders"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &Path) -> Paths {
        Paths {
            home: dir.to_path_buf(),
            socket: dir.join("planloop.sock"),
            cache_dir: dir.join("cache"),
        }
    }

    #[test]
    fn writes_always_ask_and_reads_do_not() {
        for t in READ_TOOLS {
            assert!(!always_asks(t), "{t}");
        }
        for t in [
            "contacts.create",
            "notes.create",
            "notes.append",
            "reminders.create",
            "reminders.complete",
            "reminders.update",
            "reminders.delete",
            "reminders.anything_new",
        ] {
            assert!(always_asks(t), "{t}");
        }
        // Other servers are not affected, even with the same tool names.
        assert!(!always_asks("schedule.create"));
        assert!(!always_asks("musterbook.memory.search"));
        assert!(!always_asks("contactsx.create"));
    }

    #[test]
    fn enabled_round_trips_in_a_fixed_order_and_keeps_other_settings() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        crate::settings::set_default(&p, Some("local/coder")).unwrap();
        assert!(stored(&p).is_empty());
        assert_eq!(set_enabled(&p, "reminders", true).unwrap(), ["reminders"]);
        assert_eq!(
            set_enabled(&p, "contacts", true).unwrap(),
            ["contacts", "reminders"]
        );
        assert_eq!(
            set_enabled(&p, "contacts", true).unwrap(),
            ["contacts", "reminders"]
        );
        assert_eq!(set_enabled(&p, "reminders", false).unwrap(), ["contacts"]);
        assert_eq!(stored(&p), ["contacts"]);
        assert!(set_enabled(&p, "photos", true).is_err());
        assert_eq!(
            set_enabled(&p, "contacts", false).unwrap(),
            Vec::<String>::new()
        );
        let raw: Value =
            serde_json::from_slice(&std::fs::read(d.path().join("settings.json")).unwrap())
                .unwrap();
        assert!(raw.get(SETTINGS_KEY).is_none());
        assert_eq!(raw["default_alias"], "local/coder");
    }

    #[test]
    fn unknown_names_in_settings_are_dropped() {
        assert_eq!(
            from_value(&json!(["photos", "notes", 3, "contacts"])),
            ["contacts", "notes"]
        );
        assert!(from_value(&json!("contacts")).is_empty());
    }

    fn executable(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn finds_the_helper_from_the_env_or_path() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let helper = executable(&bin, HELPER_NAME);
        let path =
            std::env::join_paths(["relative/dir".into(), d.path().to_path_buf(), bin.clone()])
                .unwrap();
        assert_eq!(helper_in(None, Some(path.clone())), Some(helper.clone()));
        // The env var wins, and must name an executable file by absolute path.
        let other = executable(d.path(), "elsewhere");
        assert_eq!(
            helper_in(Some(other.clone().into()), Some(path.clone())),
            Some(other)
        );
        assert_eq!(
            helper_in(Some("kip-connections".into()), Some(path.clone())),
            None
        );
        assert_eq!(
            helper_in(Some(d.path().join("missing").into()), Some(path)),
            None
        );
        // Not executable: not found.
        std::fs::write(d.path().join(HELPER_NAME), "x").unwrap();
        assert_eq!(helper_in(None, Some(d.path().as_os_str().to_owned())), None);
        assert_eq!(helper_in(None, None), None);
    }

    #[test]
    fn apply_adds_host_servers_for_the_ones_that_are_on() {
        let mut cfg: Config = serde_yaml_ng::from_str(
            "schema: 1\nmodels: {default: a, aliases: {a: {base_url: 'http://127.0.0.1:1/v1', model: m}}}\ntools:\n  mcp_servers:\n    notes: {command: my-notes, args: [serve], trust: host}\n",
        )
        .unwrap();
        let helper = Path::new("/Applications/Kip.app/Contents/Helpers/kip-connections");
        let on = vec![
            "contacts".to_string(),
            "notes".to_string(),
            "photos".to_string(),
        ];
        apply(&mut cfg, &on, None);
        assert!(!cfg.tools.mcp_servers.contains_key("contacts"));
        apply(&mut cfg, &on, Some(helper));
        let c = &cfg.tools.mcp_servers["contacts"];
        assert_eq!(c.command, helper.to_string_lossy());
        assert_eq!(c.args, ["mcp", "contacts"]);
        assert_eq!(c.trust, "host");
        // The person's own `notes` server stays.
        assert_eq!(cfg.tools.mcp_servers["notes"].command, "my-notes");
        assert!(!cfg.tools.mcp_servers.contains_key("reminders"));
        assert!(!cfg.tools.mcp_servers.contains_key("photos"));
    }

    #[test]
    fn view_reports_each_connection() {
        let on = vec!["reminders".to_string()];
        let report = json!({"contacts": "granted", "notes": "weird", "reminders": "denied"});
        let v = view(&on, true, Some(&report));
        assert_eq!(v["available"], true);
        assert!(v.get("problem").is_none());
        assert_eq!(
            v["connections"],
            json!([
                {"id": "contacts", "enabled": false, "access": "granted"},
                {"id": "notes", "enabled": false, "access": "unknown"},
                {"id": "reminders", "enabled": true, "access": "denied"},
            ])
        );
        let v = view(&on, false, None);
        assert_eq!(v["available"], false);
        assert_eq!(v["connections"][2]["access"], "unknown");
        let problem = v["problem"].as_str().unwrap();
        assert!(!problem.contains("planloop") && !problem.contains("helper"));
    }

    #[tokio::test]
    async fn reads_the_helpers_access_report() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let good = d.path().join("good");
        std::fs::write(
            &good,
            "#!/bin/sh\n[ \"$1\" = status ] && echo '{\"contacts\":\"granted\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            access_report(&good).await,
            Some(json!({"contacts": "granted"}))
        );
        let bad = d.path().join("bad");
        std::fs::write(&bad, "#!/bin/sh\necho nope; exit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(access_report(&bad).await, None);
    }
}
