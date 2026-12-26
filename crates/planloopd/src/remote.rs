//! The optional network listener for the native apps (Kip on Mac, iPhone and iPad).
//!
//! Off unless `PLANLOOP_LISTEN` names an address, such as `100.101.102.103:7420` (a Tailscale
//! address) or `192.168.1.20:7420`. It serves the socket's routes, and every request must carry
//! `Authorization: Bearer <token>` with a paired device's token (see `devices`). The one
//! exception is `POST /v1/pair`, which trades a one-time pairing code for a device's token.
//! The device routes (`/v1/devices…`) need an admin device. Before devices there was one shared
//! token in `remote-token`; it is still accepted, as an admin device, until it is removed.
//!
//! The listener speaks plain HTTP, so it refuses addresses that can be reached from the
//! internet: only loopback, private (RFC 1918), shared (100.64.0.0/10, which Tailscale uses)
//! and unique local IPv6 (fc00::/7, Tailscale's fd7a:115c:a1e0::/48 included) addresses are
//! allowed, and never the unspecified address (0.0.0.0 or ::). Over Tailscale the link itself
//! is encrypted; on a home network, the token is what stands between the agent and the LAN.
//!
//! The usual setup puts `tailscale serve` in front: planloopd listens on `127.0.0.1:<port>`,
//! Tailscale answers `https://<machine>.<tailnet>.ts.net` with a real certificate and passes
//! requests to it, and `PLANLOOP_PUBLIC_URL` names that https address so `--pair` links to it.
//! The bearer token is still checked on every request, whoever forwarded it.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::json;

use crate::devices::Devices;
use crate::paths::Paths;

/// The custom URL scheme Kip registers. `pair_link` builds a link it opens to connect.
pub const PAIR_SCHEME: &str = "kip";
const TOKEN_FILE: &str = "remote-token";
const TOKEN_BYTES: usize = 32;

/// Where the network listener serves.
#[derive(Clone, Debug)]
pub struct Remote {
    pub addr: SocketAddr,
    /// `PLANLOOP_PUBLIC_URL`: the https address a proxy in front answers on (`tailscale
    /// serve`). The pairing link uses it instead of the bound address.
    pub public_url: Option<String>,
}

impl Remote {
    /// `PLANLOOP_LISTEN` from the environment: `None` when it is unset or empty.
    /// `PLANLOOP_PUBLIC_URL` is read with it.
    pub fn from_env(paths: &Paths) -> Result<Option<Remote>, String> {
        let public = std::env::var("PLANLOOP_PUBLIC_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        match std::env::var("PLANLOOP_LISTEN") {
            Ok(v) if !v.trim().is_empty() => {
                let mut r = Remote::new(v.trim(), paths)?;
                if let Some(u) = public {
                    r.public_url = Some(parse_public_url(&u)?);
                }
                Ok(Some(r))
            }
            _ if public.is_some() => Err("PLANLOOP_PUBLIC_URL needs PLANLOOP_LISTEN, the address the proxy forwards to, e.g. PLANLOOP_LISTEN=127.0.0.1:7878 for `tailscale serve --bg 7878`".into()),
            _ => Ok(None),
        }
    }

    /// Parse and check `listen`. Tokens are the paired devices' (`devices`).
    pub fn new(listen: &str, _paths: &Paths) -> Result<Remote, String> {
        let addr = parse_listen(listen)?;
        Ok(Remote {
            addr,
            public_url: None,
        })
    }

    /// The base URL a client uses. `addr` is the bound address, which differs from
    /// `self.addr` only when port 0 was asked for.
    pub fn base_url(addr: SocketAddr) -> String {
        format!("http://{addr}")
    }

    /// The URL a device connects to: `PLANLOOP_PUBLIC_URL` when set, else the bound address.
    pub fn url(&self, addr: SocketAddr) -> String {
        self.public_url
            .clone()
            .unwrap_or_else(|| Remote::base_url(addr))
    }

    /// `kip://pair?url=…&code=…`: opening it in Kip fills in the agent's address and a
    /// one-time pairing code, which Kip trades for its own token (`POST /v1/pair`).
    pub fn pair_link(&self, addr: SocketAddr, code: &str) -> String {
        pair_link(&self.url(addr), code)
    }
}

/// `kip://pair?url=…&code=…` for a device to connect to `url`.
pub fn pair_link(url: &str, code: &str) -> String {
    format!(
        "{PAIR_SCHEME}://pair?url={}&code={}",
        percent_encode(url),
        percent_encode(code)
    )
}

/// The older shared token's file, `remote-token` next to the socket.
pub fn token_path(paths: &Paths) -> PathBuf {
    paths.socket_dir().join(TOKEN_FILE)
}

/// Makes (or reads) the older shared token. Only tests and old setups use it: devices pair
/// with codes now.
pub fn create_legacy_token(paths: &Paths) -> Result<String, String> {
    load_or_create_token(&token_path(paths))
}

/// `host:port` with an IP address (not a name, so what is checked is what is bound).
pub fn parse_listen(listen: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = listen.parse().map_err(|_| {
        format!(
            "PLANLOOP_LISTEN={listen:?} is not an IP address and port, e.g. 100.101.102.103:7420 or [fd7a:115c:a1e0::1]:7420"
        )
    })?;
    check_ip(addr.ip()).map_err(|why| format!("PLANLOOP_LISTEN={listen}: {why}"))?;
    Ok(addr)
}

/// `PLANLOOP_PUBLIC_URL`: `https://` and a host name, with an optional port and nothing after
/// it. Only https, because a proxy in front is there to give the apps a certificate; for plain
/// http the bound address already is the URL.
pub fn parse_public_url(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    let bad = || {
        format!(
            "PLANLOOP_PUBLIC_URL={url:?} is not an https address with only a host and port, e.g. https://studio.tail1234.ts.net"
        )
    };
    let rest = url.strip_prefix("https://").ok_or_else(bad)?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, Some(p)),
        _ => (rest, None),
    };
    let host_ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'));
    let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0));
    if host_ok && port_ok {
        Ok(url.to_string())
    } else {
        Err(bad())
    }
}

/// Only addresses that can't be reached from the internet: the listener is plain HTTP.
pub fn check_ip(ip: IpAddr) -> Result<(), String> {
    if ip.is_unspecified() {
        return Err("listening on every interface is refused; name one address, such as this Mac's Tailscale address".into());
    }
    let ok = match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                // 100.64.0.0/10: shared address space, which Tailscale hands out.
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            // fc00::/7: unique local addresses, Tailscale's fd7a:115c:a1e0::/48 among them.
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{ip} can be reached from the internet, and this listener is plain HTTP; use a Tailscale, private or loopback address"
        ))
    }
}

/// Reads the token, or makes one (0600, never replacing a file another process made meanwhile).
fn load_or_create_token(path: &Path) -> Result<String, String> {
    if let Some(dir) = path.parent() {
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
    }
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mode = std::fs::metadata(path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(format!(
                    "{} is readable by other users; chmod 600 it, or delete it to make a new token",
                    path.display()
                ));
            }
            let token = text.trim().to_string();
            if !valid_token(&token) {
                return Err(format!(
                    "{} does not hold a token; delete it to make a new one",
                    path.display()
                ));
            }
            return Ok(token);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let token = new_token()?;
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match created {
        Ok(mut f) => {
            f.write_all(format!("{token}\n").as_bytes())
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(token)
        }
        // Another planloopd made it first: use theirs.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => load_or_create_token(path),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn valid_token(t: &str) -> bool {
    t.len() == TOKEN_BYTES * 2 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn new_token() -> Result<String, String> {
    let mut buf = [0u8; TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Compares in time that depends only on the lengths, so a wrong token's timing says nothing
/// about how much of it was right.
#[cfg(test)]
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A coding agent's sign-in routes. Keys go through them, so the network listener never
/// serves them, not even to an admin device: a proxy in front (`tailscale serve`) makes a
/// phone's request look local. Kip on the Mac uses the loopback door instead.
pub fn is_sign_in(path: &str) -> bool {
    path.strip_prefix("/v1/coding-agents/")
        .is_some_and(|rest| rest.split('/').nth(1) == Some("sign-in"))
}

/// Saving or removing a model service's key, refused on the network for the same reason. Which
/// services have one (`GET /v1/keys`) is fine to read there: the answer holds no key.
pub fn is_key_change(method: &axum::http::Method, path: &str) -> bool {
    path.starts_with("/v1/keys") && method != axum::http::Method::GET
}

/// The loopback sign-in door: an admin device's token, and nothing else.
pub async fn require_admin_device(
    State(devices): State<Arc<Devices>>,
    req: Request,
    next: Next,
) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    match given.and_then(|t| devices.check(t)) {
        Some(c) if c.admin => next.run(req).await,
        Some(_) => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "coding agents are signed in with Kip on the Mac that runs them",
                "code": "mac_only",
            })),
        )
            .into_response(),
        None => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "this device isn't paired (missing or wrong token); pair it again",
                "code": "unpaired",
            })),
        )
            .into_response(),
    }
}

/// Lets a request through only with `Authorization: Bearer <token>` of a paired device, and
/// the device routes only for an admin device. The caller goes into the request's extensions.
pub async fn require_device(
    State(devices): State<Arc<Devices>>,
    mut req: Request,
    next: Next,
) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let caller = given.and_then(|t| devices.check(t));
    match caller {
        Some(c)
            if !c.admin
                && !member_may(&c, req.uri().path())
                && ["/v1/devices", "/v1/renders"]
                    .iter()
                    .any(|p| req.uri().path().starts_with(p)) =>
        {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "only the Mac that runs the agent can manage paired devices",
                    "code": "not_admin",
                })),
            )
                .into_response()
        }
        Some(_) if is_key_change(req.method(), req.uri().path()) => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "keys are added and removed with Kip on the Mac that runs it",
                "code": "mac_only",
            })),
        )
            .into_response(),
        Some(_) if is_sign_in(req.uri().path()) => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "coding agents are signed in with Kip on the Mac that runs them",
                "code": "mac_only",
            })),
        )
            .into_response(),
        Some(c)
            if !c.admin
                && req.uri().path().starts_with("/v1/coding-agents")
                && req.method() != axum::http::Method::GET =>
        {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "coding agents are added and removed on the Mac",
                    "code": "not_admin",
                })),
            )
                .into_response()
        }
        Some(c) => {
            let id = c.id.clone();
            req.extensions_mut().insert(c);
            let response = next.run(req).await;
            end_streams_when_removed(response, devices, id)
        }
        None => {
            let mut r = (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "this device isn't paired (missing or wrong token); pair it again",
                    "code": "unpaired",
                })),
            )
                .into_response();
            r.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"planloop\""),
            );
            r
        }
    }
}

/// A family member's device manages their own space's devices and renders its previews (Kip in
/// their own Mac login does both); the device routes check that it's their own. The owner's
/// other devices still can't, and nobody but the owner's Mac reaches Tailscale or the Mac's
/// sign-in door.
fn member_may(c: &crate::devices::Caller, path: &str) -> bool {
    c.person != crate::people::OWNER
        && !path.starts_with("/v1/devices/pairing/tailscale")
        && !path.starts_with("/v1/devices/this-mac")
}

/// How often a long-lived response (the event stream) checks that its device is still paired.
pub const STREAM_RECHECK: std::time::Duration = std::time::Duration::from_secs(3);

/// A device that's removed loses its open event stream within `STREAM_RECHECK`, not only its
/// next request: the token was checked once, when the stream started.
fn end_streams_when_removed(response: Response, devices: Arc<Devices>, id: String) -> Response {
    let is_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if !is_stream {
        return response;
    }
    let (parts, body) = response.into_parts();
    let removed = async move {
        loop {
            tokio::time::sleep(STREAM_RECHECK).await;
            let (d, i) = (devices.clone(), id.clone());
            let still = tokio::task::spawn_blocking(move || d.contains(&i))
                .await
                .unwrap_or(true);
            if !still {
                break;
            }
        }
    };
    let body = Body::from_stream(body.into_data_stream().take_until(Box::pin(removed)));
    Response::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_off_the_internet_are_allowed() {
        for ok in [
            "127.0.0.1:7420",
            "10.0.0.5:7420",
            "172.16.4.1:7420",
            "192.168.1.20:7420",
            "100.64.0.1:7420",
            "100.127.255.254:7420",
            "[::1]:7420",
            "[fd7a:115c:a1e0::1234]:7420",
            "[fc00::1]:7420",
        ] {
            assert!(parse_listen(ok).is_ok(), "{ok} refused");
        }
        for bad in [
            "0.0.0.0:7420",
            "[::]:7420",
            "8.8.8.8:7420",
            "100.128.0.1:7420",
            "100.63.255.255:7420",
            "[2001:db8::1]:7420",
            "mac-studio.local:7420",
            "7420",
        ] {
            assert!(parse_listen(bad).is_err(), "{bad} allowed");
        }
    }

    #[test]
    fn the_legacy_token_is_made_once_0600_and_kept() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let a = create_legacy_token(&paths).unwrap();
        let p = token_path(&paths);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(valid_token(&a));
        let b = create_legacy_token(&paths).unwrap();
        assert_eq!(a, b, "a restart must keep the token");
    }

    #[test]
    fn starting_a_listener_makes_no_shared_token() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        Remote::new("127.0.0.1:0", &paths).unwrap();
        assert!(!token_path(&paths).exists());
    }

    #[test]
    fn a_legacy_token_others_can_read_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        create_legacy_token(&paths).unwrap();
        let p = token_path(&paths);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = create_legacy_token(&paths).unwrap_err();
        assert!(e.contains("readable by other users"), "{e}");
    }

    #[test]
    fn the_pair_link_carries_the_url_and_a_code() {
        let r = Remote {
            addr: "100.101.102.103:7420".parse().unwrap(),
            public_url: None,
        };
        assert_eq!(
            r.pair_link(r.addr, &"ab".repeat(16)),
            format!(
                "kip://pair?url=http%3A%2F%2F100.101.102.103%3A7420&code={}",
                "ab".repeat(16)
            )
        );
    }

    #[test]
    fn the_pair_link_prefers_the_public_url() {
        let r = Remote {
            addr: "127.0.0.1:7878".parse().unwrap(),
            public_url: Some(parse_public_url("https://studio.tail1234.ts.net/").unwrap()),
        };
        assert_eq!(r.url(r.addr), "https://studio.tail1234.ts.net");
        assert_eq!(
            r.pair_link(r.addr, "cd"),
            "kip://pair?url=https%3A%2F%2Fstudio.tail1234.ts.net&code=cd"
        );
    }

    #[test]
    fn the_public_url_is_https_with_only_a_host_and_port() {
        assert_eq!(
            parse_public_url("https://studio.tail1234.ts.net:8443").unwrap(),
            "https://studio.tail1234.ts.net:8443"
        );
        for bad in [
            "http://studio.tail1234.ts.net",
            "studio.tail1234.ts.net",
            "https://",
            "https://studio.ts.net/v1",
            "https://studio.ts.net?x=1",
            "https://user@studio.ts.net",
            "https://studio.ts.net:0",
            "https://studio.ts.net:99999",
        ] {
            assert!(parse_public_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_comparison() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"abcd"));
    }
}
