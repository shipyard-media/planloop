//! Finding the address a phone uses to reach this Mac through Tailscale.
//!
//! The usual setup keeps planloopd's network listener on `127.0.0.1:<port>` and lets
//! `tailscale serve` answer `https://<machine>.<tailnet>.ts.net` in front of it. A pairing link
//! must never carry the loopback address, which no phone can reach, so when the listener is on
//! loopback and `PLANLOOP_PUBLIC_URL` isn't set, planloopd asks the Tailscale CLI whether this
//! Mac serves that port, and links to the https address it finds. When it doesn't, the answer
//! says what's missing (`Problem`), in a code the apps turn into plain words.
//!
//! Only `tailscale serve` counts, never Funnel: a port shared with the whole internet is refused.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

/// Where the Tailscale app keeps its CLI on a Mac, when `tailscale` isn't on the PATH.
const MAC_APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
/// How long one CLI call may take before planloopd gives up on it.
const CLI_SECS: u64 = 8;

/// Why a phone can't reach this Mac yet. `code()` is what the API sends.
#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// No network listener at all (`PLANLOOP_LISTEN` unset).
    NoListener,
    /// The Tailscale CLI isn't installed (or can't be found).
    NotInstalled,
    /// Tailscale is installed but stopped, or signed out.
    NotRunning,
    /// MagicDNS or HTTPS Certificates are off for the tailnet.
    HttpsOff,
    /// Tailscale runs, with HTTPS, but doesn't serve this port yet.
    NotServed {
        /// This Mac's MagicDNS name, without the trailing dot.
        name: String,
    },
    /// The port is shared with the whole internet through Tailscale Funnel.
    Funnel,
    /// The CLI answered with something planloopd couldn't read.
    Unknown(String),
}

impl Problem {
    pub fn code(&self) -> &'static str {
        match self {
            Problem::NoListener => "no_listener",
            Problem::NotInstalled => "tailscale_missing",
            Problem::NotRunning => "tailscale_off",
            Problem::HttpsOff => "tailscale_https_off",
            Problem::NotServed { .. } => "tailscale_not_serving",
            Problem::Funnel => "tailscale_funnel",
            Problem::Unknown(_) => "tailscale_unknown",
        }
    }

    /// For the CLI and logs. The apps show their own words for `code()`.
    pub fn message(&self, port: u16) -> String {
        match self {
            Problem::NoListener => "other devices can't reach this Mac: set PLANLOOP_LISTEN, e.g. PLANLOOP_LISTEN=127.0.0.1:7878 behind `tailscale serve --bg 7878`".into(),
            Problem::NotInstalled => "Tailscale isn't installed on this Mac; install it from https://tailscale.com/download and sign in".into(),
            Problem::NotRunning => "Tailscale is turned off or signed out on this Mac; open Tailscale and sign in".into(),
            Problem::HttpsOff => "turn on MagicDNS and HTTPS Certificates on the DNS page of the Tailscale admin console (https://login.tailscale.com/admin/dns)".into(),
            Problem::NotServed { name } => format!("Tailscale doesn't serve this Mac's port {port} yet; run `tailscale serve --bg {port}` to answer https://{name}"),
            Problem::Funnel => format!("port {port} is shared with the whole internet through Tailscale Funnel; turn Funnel off (`tailscale funnel reset`) before pairing"),
            Problem::Unknown(why) => format!("couldn't read Tailscale's state: {why}"),
        }
    }
}

/// The Tailscale CLI to ask. `None` looks for `tailscale` on the PATH, then in the Mac app.
#[derive(Clone, Debug, Default)]
pub struct Tailscale {
    pub cli: Option<PathBuf>,
}

impl Tailscale {
    /// `PLANLOOP_TAILSCALE` names the CLI; otherwise it is looked for.
    pub fn from_env() -> Tailscale {
        Tailscale {
            cli: std::env::var_os("PLANLOOP_TAILSCALE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }

    fn find_cli(&self) -> Option<PathBuf> {
        if let Some(p) = &self.cli {
            return is_executable(p).then(|| p.clone());
        }
        let on_path = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("tailscale"))
                .find(|p| is_executable(p))
        });
        on_path.or_else(|| {
            let mac = PathBuf::from(MAC_APP_CLI);
            is_executable(&mac).then_some(mac)
        })
    }

    async fn run(&self, cli: &Path, args: &[&str]) -> Result<std::process::Output, String> {
        let mut cmd = tokio::process::Command::new(cli);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(CLI_SECS), cmd.output()).await {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => Err(format!("{}: {e}", cli.display())),
            Err(_) => Err(format!(
                "{} {} took too long",
                cli.display(),
                args.join(" ")
            )),
        }
    }

    async fn json(&self, cli: &Path, args: &[&str]) -> Result<Value, String> {
        let out = self.run(cli, args).await?;
        serde_json::from_slice(&out.stdout).map_err(|_| {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim();
            if err.is_empty() {
                format!("`tailscale {}` gave no JSON", args.join(" "))
            } else {
                err.lines().next().unwrap_or(err).to_string()
            }
        })
    }

    /// The https address that reaches `127.0.0.1:<port>` through `tailscale serve`, or what's
    /// missing.
    pub async fn url_for(&self, port: u16) -> Result<String, Problem> {
        let cli = self.find_cli().ok_or(Problem::NotInstalled)?;
        let status = match self.json(&cli, &["status", "--json"]).await {
            Ok(v) => v,
            // The CLI is there but its daemon isn't: the app is quit.
            Err(_) => return Err(Problem::NotRunning),
        };
        let name = node_name(&status)?;
        let serve = self
            .json(&cli, &["serve", "status", "--json"])
            .await
            .map_err(Problem::Unknown)?;
        served_url(&serve, &name, port)
    }

    /// Runs `tailscale serve --bg <port>`, so `https://<name>` reaches this Mac's port, and
    /// gives back that address. Only when nothing else stands in the way (`url_for` said
    /// `NotServed`), so it never turns on HTTPS or Funnel or changes another port.
    pub async fn serve(&self, port: u16) -> Result<String, Problem> {
        match self.url_for(port).await {
            Err(Problem::NotServed { .. }) => {}
            other => return other,
        }
        let cli = self.find_cli().ok_or(Problem::NotInstalled)?;
        let port_arg = port.to_string();
        let out = self
            .run(&cli, &["serve", "--bg", &port_arg])
            .await
            .map_err(Problem::Unknown)?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(Problem::Unknown(
                err.trim()
                    .lines()
                    .next()
                    .unwrap_or("tailscale serve failed")
                    .to_string(),
            ));
        }
        self.url_for(port).await
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// This Mac's MagicDNS name from `tailscale status --json`, once it is signed in with HTTPS on.
pub fn node_name(status: &Value) -> Result<String, Problem> {
    let state = status["BackendState"].as_str().unwrap_or("");
    if state != "Running" {
        return Err(Problem::NotRunning);
    }
    let name = status["Self"]["DNSName"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let certs: Vec<String> = status["CertDomains"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d.as_str())
                .map(|d| d.trim_end_matches('.').to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    if name.is_empty() || !certs.contains(&name) {
        return Err(Problem::HttpsOff);
    }
    Ok(name)
}

/// The https address `tailscale serve status --json` forwards to `127.0.0.1:<port>` on `name`.
///
/// The JSON looks like `{"TCP": {"443": {"HTTPS": true}}, "Web": {"<name>:443": {"Handlers":
/// {"/": {"Proxy": "http://127.0.0.1:7878"}}}}, "AllowFunnel": {"<name>:443": true}}`.
pub fn served_url(serve: &Value, name: &str, port: u16) -> Result<String, Problem> {
    let web = serve["Web"].as_object();
    let mut funnel = false;
    for (host_port, site) in web.into_iter().flatten() {
        let Some((host, https_port)) = host_port.rsplit_once(':') else {
            continue;
        };
        if !host.trim_end_matches('.').eq_ignore_ascii_case(name) {
            continue;
        }
        let Ok(https_port) = https_port.parse::<u16>() else {
            continue;
        };
        let root = &site["Handlers"]["/"]["Proxy"];
        if !root.as_str().is_some_and(|p| proxies_to(p, port)) {
            continue;
        }
        if serve["AllowFunnel"][host_port].as_bool() == Some(true) {
            funnel = true;
            continue;
        }
        return Ok(if https_port == 443 {
            format!("https://{name}")
        } else {
            format!("https://{name}:{https_port}")
        });
    }
    if funnel {
        Err(Problem::Funnel)
    } else {
        Err(Problem::NotServed {
            name: name.to_string(),
        })
    }
}

/// Whether a `Proxy` target (`http://127.0.0.1:7878`, `localhost:7878`, `http://[::1]:7878/`)
/// is this Mac's own port.
fn proxies_to(target: &str, port: u16) -> bool {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https+insecure://"))
        .unwrap_or(target);
    let hostport = rest.split('/').next().unwrap_or("");
    let Some((host, p)) = hostport.rsplit_once(':') else {
        return false;
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]") && p.parse::<u16>() == Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NAME: &str = "todds-macbook-air.tail1234.ts.net";

    fn status(state: &str, https: bool) -> Value {
        json!({
            "BackendState": state,
            "Self": {"DNSName": format!("{NAME}.")},
            "CertDomains": if https { json!([NAME]) } else { Value::Null },
        })
    }

    #[test]
    fn the_name_needs_tailscale_running_with_https() {
        assert_eq!(node_name(&status("Running", true)).unwrap(), NAME);
        assert_eq!(
            node_name(&status("NeedsLogin", true)),
            Err(Problem::NotRunning)
        );
        assert_eq!(
            node_name(&status("Stopped", true)),
            Err(Problem::NotRunning)
        );
        assert_eq!(node_name(&status("Running", false)), Err(Problem::HttpsOff));
        assert_eq!(node_name(&json!({})), Err(Problem::NotRunning));
    }

    fn serving(proxy: &str, https_port: u16, funnel: bool) -> Value {
        let key = format!("{NAME}:{https_port}");
        json!({
            "TCP": {https_port.to_string(): {"HTTPS": true}},
            "Web": {key.clone(): {"Handlers": {"/": {"Proxy": proxy}}}},
            "AllowFunnel": if funnel { json!({key: true}) } else { json!({}) },
        })
    }

    #[test]
    fn the_served_address_is_https_on_the_mac_name() {
        assert_eq!(
            served_url(&serving("http://127.0.0.1:7878", 443, false), NAME, 7878).unwrap(),
            format!("https://{NAME}")
        );
        assert_eq!(
            served_url(&serving("http://localhost:7878", 8443, false), NAME, 7878).unwrap(),
            format!("https://{NAME}:8443")
        );
    }

    #[test]
    fn another_port_or_nothing_served_is_not_serving() {
        let not = Problem::NotServed { name: NAME.into() };
        assert_eq!(served_url(&json!({}), NAME, 7878), Err(not.clone()));
        assert_eq!(
            served_url(&serving("http://127.0.0.1:3000", 443, false), NAME, 7878),
            Err(not.clone())
        );
        // Another machine's name, or something else on this one.
        assert_eq!(
            served_url(&serving("http://10.0.0.5:7878", 443, false), NAME, 7878),
            Err(not)
        );
    }

    #[test]
    fn funnel_is_refused() {
        assert_eq!(
            served_url(&serving("http://127.0.0.1:7878", 443, true), NAME, 7878),
            Err(Problem::Funnel)
        );
    }

    #[test]
    fn proxy_targets() {
        assert!(proxies_to("http://127.0.0.1:7878", 7878));
        assert!(proxies_to("http://127.0.0.1:7878/", 7878));
        assert!(proxies_to("localhost:7878", 7878));
        assert!(proxies_to("http://[::1]:7878", 7878));
        assert!(!proxies_to("http://127.0.0.1:78780", 7878));
        assert!(!proxies_to("http://192.168.1.5:7878", 7878));
        assert!(!proxies_to("text:hello", 7878));
    }
}
