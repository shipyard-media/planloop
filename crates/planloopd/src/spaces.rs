//! A space for each person who uses this Mac's agent (`people`).
//!
//! The owner's space is this planloopd, unchanged. Each other person's space is a planloopd of
//! its own, started and watched by this one, with its own home (`<home>/people/<id>/`: their
//! conversations, plans, settings, schedule, workspaces and memory), its own socket and its own
//! cache. Nothing of one space is in another's process, so a person's devices can only ever be
//! served their own conversations, approvals and live events, however a route is written.
//!
//! A person's devices still talk to the network listener here: once a request's token names a
//! device of someone else's space, [`forward`] passes it, as is but for the token, to that
//! space's socket, and streams the answer back. The routes about people and devices stay here.
//!
//! A space reads the owner's `config.yaml` (the models and keys are the household's), with what
//! must stay personal put back in its own place ([`member_config`]): memory in its own
//! Musterbook root, files in its own folders, and no host MCP servers but memory. It tells exeat
//! whose work it is with `EXEAT_PERSON`, so exeat can keep sandboxes, approvals, allowed sites
//! and usage apart too.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::paths::Paths;
use crate::people::OWNER;

/// Set in a space's own planloopd: the person it serves.
pub const PERSON_ENV: &str = "PLANLOOP_PERSON";
/// Set in a space's own planloopd: the owner's `config.yaml`, which it reads.
pub const OWNER_CONFIG_ENV: &str = "PLANLOOP_OWNER_CONFIG";
/// Overrides the planloopd binary spaces run (tests).
pub const BIN_ENV: &str = "PLANLOOP_SPACE_BIN";
/// Passed to everything a space starts, so exeat knows whose work it is.
pub const EXEAT_PERSON_ENV: &str = "EXEAT_PERSON";

/// The person this process serves: the owner unless it is someone's space.
pub fn this_person() -> String {
    std::env::var(PERSON_ENV)
        .ok()
        .filter(|p| crate::people::valid_id(p))
        .unwrap_or_else(|| OWNER.to_string())
}

/// The owner's `config.yaml` when this process is a family member's space, else `None`.
pub fn owner_config() -> Option<PathBuf> {
    std::env::var_os(OWNER_CONFIG_ENV).map(PathBuf::from)
}

/// Whether this process is a family member's space. A plan the owner signed in to is only for
/// the owner, so a space never offers or uses one (kip#202).
pub fn is_member() -> bool {
    std::env::var_os(OWNER_CONFIG_ENV).is_some()
}

/// Where `person`'s space lives, given the owner's paths.
pub fn member_paths(owner: &Paths, person: &str) -> Paths {
    Paths {
        home: owner.home.join("people").join(person),
        socket: owner
            .socket_dir()
            .join("people")
            .join(format!("{person}.sock")),
        cache_dir: owner.cache_dir.join("people").join(person),
    }
}

/// The owner's config as `home`'s space sees it: the same models, limits and coding agents, with
/// memory in the space's own Musterbook root, its files in its own folders, and no other host
/// MCP server (the owner's notes, Apple data or remote servers are theirs).
pub fn member_config(mut cfg: Config, home: &Path) -> Config {
    let memory = home.join("memory");
    let work = home.join("work");
    cfg.tools
        .mcp_servers
        .retain(|_, s| is_musterbook(&s.command));
    for s in cfg.tools.mcp_servers.values_mut() {
        let mut args = Vec::with_capacity(s.args.len() + 2);
        let mut skip = false;
        for a in &s.args {
            if skip {
                skip = false;
                continue;
            }
            if a == "--root" {
                skip = true;
                continue;
            }
            if a.starts_with("--root=") {
                continue;
            }
            args.push(a.clone());
        }
        args.push("--root".into());
        args.push(memory.to_string_lossy().into_owned());
        s.args = args;
    }
    cfg.exeat.projects.clear();
    if let Some(t) = cfg.exeat.tools.as_mut() {
        t.project = work.to_string_lossy().into_owned();
    }
    cfg
}

fn is_musterbook(command: &str) -> bool {
    Path::new(command)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "musterbook")
}

/// Makes a space's folders, private to this user.
pub fn prepare(paths: &Paths) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    for d in [
        paths.home.clone(),
        paths.home.join("memory"),
        paths.home.join("work"),
        paths.socket_dir(),
        paths.cache_dir.clone(),
    ] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&d)
            .map_err(|e| format!("{}: {e}", d.display()))?;
    }
    Ok(())
}

struct Running {
    stop: CancellationToken,
}

/// The spaces this planloopd runs, one planloopd each.
pub struct Spaces {
    owner: Paths,
    bin: Option<PathBuf>,
    running: Mutex<HashMap<String, Running>>,
}

impl Spaces {
    pub fn new(owner: &Paths) -> Arc<Spaces> {
        let bin = std::env::var_os(BIN_ENV)
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok());
        Arc::new(Spaces {
            owner: owner.clone(),
            bin,
            running: Mutex::new(HashMap::new()),
        })
    }

    pub fn socket(&self, person: &str) -> PathBuf {
        member_paths(&self.owner, person).socket
    }

    /// Starts `person`'s space unless it runs already, and keeps it running until
    /// [`Spaces::stop`] or [`Spaces::stop_all`].
    pub fn start(self: &Arc<Self>, person: &str) -> Result<(), String> {
        if person == OWNER || !crate::people::valid_id(person) {
            return Err(format!("{person} has no space of their own"));
        }
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        if running.contains_key(person) {
            return Ok(());
        }
        let bin = self
            .bin
            .clone()
            .ok_or_else(|| "can't find planloopd to start a space".to_string())?;
        let paths = member_paths(&self.owner, person);
        prepare(&paths)?;
        let stop = CancellationToken::new();
        running.insert(person.to_string(), Running { stop: stop.clone() });
        let owner_config = self.owner.config();
        let person = person.to_string();
        tokio::spawn(async move {
            let mut wait = Duration::from_millis(500);
            loop {
                let mut cmd = tokio::process::Command::new(&bin);
                cmd.env("PLANLOOP_HOME", &paths.home)
                    .env("PLANLOOP_SOCKET", &paths.socket)
                    .env("PLANLOOP_CACHE", &paths.cache_dir)
                    .env(PERSON_ENV, &person)
                    .env(EXEAT_PERSON_ENV, &person)
                    .env(OWNER_CONFIG_ENV, &owner_config)
                    .env_remove("PLANLOOP_LISTEN")
                    .env_remove("PLANLOOP_PUBLIC_URL")
                    .stdin(Stdio::null())
                    .kill_on_drop(true);
                let started = std::time::Instant::now();
                match cmd.spawn() {
                    Ok(mut child) => {
                        tokio::select! {
                            status = child.wait() => {
                                eprintln!("planloopd: {person}'s space stopped ({status:?}); starting it again");
                            }
                            _ = stop.cancelled() => {
                                // SIGTERM first, so the space ends its runs cleanly.
                                if let Some(pid) = child.id() {
                                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                                }
                                if tokio::time::timeout(Duration::from_secs(10), child.wait()).await.is_err() {
                                    let _ = child.kill().await;
                                }
                                return;
                            }
                        }
                    }
                    Err(e) => eprintln!("planloopd: can't start {person}'s space: {e}"),
                }
                if started.elapsed() > Duration::from_secs(60) {
                    wait = Duration::from_millis(500);
                }
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = stop.cancelled() => return,
                }
                wait = (wait * 2).min(Duration::from_secs(30));
            }
        });
        Ok(())
    }

    pub fn stop(&self, person: &str) {
        let r = self
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(person);
        if let Some(r) = r {
            r.stop.cancel();
        }
    }

    pub fn stop_all(&self) {
        let all: Vec<Running> = self
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, r)| r)
            .collect();
        for r in all {
            r.stop.cancel();
        }
    }

    /// Passes a request from one of `person`'s devices to their space and streams back the
    /// answer. The token stays here: the space's socket trusts whoever can reach it.
    pub async fn forward(&self, person: &str, mut req: Request) -> Response {
        let sock = self.socket(person);
        let mut stream = None;
        // A space that is starting (or restarting) gets a few seconds to answer.
        for _ in 0..40 {
            match tokio::net::UnixStream::connect(&sock).await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(125)).await,
            }
        }
        let Some(stream) = stream else {
            return unavailable(
                "this person's space on the Mac isn't running yet; try again in a moment",
            );
        };
        let io = hyper_util::rt::TokioIo::new(stream);
        let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
            Ok(x) => x,
            Err(e) => return unavailable(&format!("this person's space didn't answer: {e}")),
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });
        // Which of their devices asks, for what only a certain one may do (`macs`).
        let device = req
            .extensions()
            .get::<crate::devices::Caller>()
            .and_then(|c| HeaderValue::from_str(&c.id).ok());
        let headers = req.headers_mut();
        headers.remove(crate::macs::DEVICE_HEADER);
        if let Some(device) = device {
            headers.insert(crate::macs::DEVICE_HEADER, device);
        }
        headers.remove(header::AUTHORIZATION);
        headers.insert(header::HOST, HeaderValue::from_static("planloop"));
        match sender.send_request(req).await {
            Ok(resp) => {
                let (parts, body) = resp.into_parts();
                Response::from_parts(parts, Body::new(body))
            }
            Err(e) => unavailable(&format!("this person's space didn't answer: {e}")),
        }
    }
}

fn unavailable(msg: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": msg, "code": "space_unavailable"})),
    )
        .into_response()
}

/// Routes the network listener answers itself for every device: who's asking, the people on
/// this Mac, devices, and pairing. Everything else goes to the caller's own space.
pub fn stays_here(path: &str) -> bool {
    path == "/v1/me"
        || path == "/v1/people"
        || path.starts_with("/v1/people/")
        || path == "/v1/devices"
        || path.starts_with("/v1/devices/")
        || path == "/v1/pair"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> Config {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    #[test]
    fn a_space_keeps_the_models_but_not_the_owners_memory_folders_or_host_servers() {
        let c = cfg("models:\n  default: m\n  aliases:\n    m: { base_url: \"http://127.0.0.1:1/v1\", model: x }\ntools:\n  mcp_servers:\n    musterbook: { command: /opt/bin/musterbook, args: [mcp, --root, /Users/todd/Musterbook], trust: host }\n    hashmark: { command: hashmark, args: [mcp], trust: host }\n    notes: { command: kip-connections, args: [notes], trust: host }\nexeat:\n  projects: [/Users/todd/Code/app]\n  tools: { project: /Users/todd/Kip }\n");
        let home = Path::new("/Users/todd/Planloop/people/p_abcd");
        let m = member_config(c, home);
        assert_eq!(m.models.default, "m");
        assert_eq!(
            m.tools.mcp_servers.keys().collect::<Vec<_>>(),
            vec!["musterbook"]
        );
        assert_eq!(
            m.tools.mcp_servers["musterbook"].args,
            vec!["mcp", "--root", "/Users/todd/Planloop/people/p_abcd/memory"]
        );
        assert!(m.exeat.projects.is_empty());
        assert_eq!(
            m.exeat.tools.unwrap().project,
            "/Users/todd/Planloop/people/p_abcd/work"
        );
    }

    #[test]
    fn an_apple_connection_turned_on_in_a_space_never_starts() {
        let mut c = cfg("models:\n  default: m\n  aliases:\n    m: { base_url: \"http://127.0.0.1:1/v1\", model: x }\n");
        crate::apple::apply(
            &mut c,
            &["contacts".to_string()],
            Some(Path::new(
                "/Applications/Kip.app/Contents/Helpers/kip-connections",
            )),
        );
        assert!(c.tools.mcp_servers.contains_key("contacts"));
        let m = member_config(c, Path::new("/Users/todd/Planloop/people/p_abcd"));
        assert!(
            m.tools.mcp_servers.is_empty(),
            "the owner's contacts stay theirs"
        );
    }

    #[test]
    fn spaces_live_under_the_owners_home_with_their_own_socket() {
        let owner = Paths::under("/tmp/pl");
        let p = member_paths(&owner, "p_abcd");
        assert_eq!(p.home, Path::new("/tmp/pl/people/p_abcd"));
        assert_eq!(p.socket, Path::new("/tmp/pl/.run/people/p_abcd.sock"));
        assert_eq!(p.cache_dir, Path::new("/tmp/pl/.cache/people/p_abcd"));
    }

    #[test]
    fn only_people_and_device_routes_stay_with_the_owner() {
        for p in [
            "/v1/me",
            "/v1/people",
            "/v1/people/p_1/pairing",
            "/v1/devices",
            "/v1/devices/pairing",
            "/v1/pair",
        ] {
            assert!(stays_here(p), "{p}");
        }
        for p in [
            "/v1/conversations",
            "/v1/events",
            "/v1/approvals",
            "/v1/usage",
            "/v1/peoplex",
            "/v1/devicesx",
        ] {
            assert!(!stays_here(p), "{p}");
        }
    }
}
