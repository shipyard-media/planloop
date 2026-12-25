//! What Kip may reach (planloop#171, kip#222), over real HTTP with a stand-in exeat that keeps
//! what was allowed the way exeat's `/v1/access` does. A test file of its own because it points
//! `EXEAT_SOCKET` at the stand-in for the whole process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use planloopd::devices::Devices;
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, RemoteListener, ServeOptions};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// An older Mac: a file somebody wrote by hand, with a key for Tavily saved earlier.
struct Mac {
    providers: Vec<String>,
    models: Vec<String>,
    new_sites: Option<String>,
    keys: Vec<String>,
}

fn no_tailscale(dir: &std::path::Path) -> Tailscale {
    Tailscale {
        cli: Some(dir.join("no-tailscale-here")),
    }
}

type Shared = Arc<Mutex<Mac>>;

/// The file's own rule keeps Exa out.
const DENIED: &str = "exa";

fn access(m: &Mac) -> Value {
    let blocked: Vec<&str> = [DENIED]
        .into_iter()
        .filter(|p| !m.providers.iter().any(|h| h == p))
        .collect();
    json!({
        "new_sites": {"now": m.new_sites.as_deref().unwrap_or("ask"), "chosen": m.new_sites, "policy": null},
        "clients": {"planloopd": {"providers": m.providers, "models": m.models, "blocked": blocked}},
    })
}

fn answer(m: &Mac, id: &str) -> (StatusCode, Json<Value>) {
    let refuse = |code: &str| {
        (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"code": code}})),
        )
    };
    if !m.providers.iter().any(|p| p == id) {
        return refuse("provider_not_allowed");
    }
    if !m.keys.iter().any(|k| k == id) {
        return refuse("no_upstream_key");
    }
    let row = json!({"title": "Tides", "url": "https://example.org/", "content": "High at 9"});
    (StatusCode::OK, Json(json!({ "results": [row] })))
}

fn exeat(mac: Shared) -> Router {
    Router::new()
        .route(
            "/v1/health",
            get(|State(m): State<Shared>| async move {
                let m = m.lock().unwrap();
                Json(json!({
                    "capabilities": ["egress.v1", "access"],
                    "egress": {"providers": m.keys, "clients": {"planloopd": m.providers}},
                }))
            }),
        )
        .route(
            "/v1/keys",
            get(|State(m): State<Shared>| async move {
                let m = m.lock().unwrap();
                let rows: Vec<Value> = ["openai", "openrouter", "tavily", "exa", "brave"]
                    .iter()
                    .map(|id| {
                        let saved = m.keys.iter().any(|k| k == id);
                        json!({"id": id, "saved": saved, "usable": saved})
                    })
                    .collect();
                Json(json!({ "keys": rows }))
            }),
        )
        .route(
            "/v1/keys/{id}",
            put(
                |State(m): State<Shared>, Path(id): Path<String>| async move {
                    m.lock().unwrap().keys.push(id);
                    Json(json!({"keys": []}))
                },
            ),
        )
        .route(
            "/v1/access",
            get(|State(m): State<Shared>| async move { Json(access(&m.lock().unwrap())) }),
        )
        .route(
            "/v1/access/new-sites",
            put(|State(m): State<Shared>, Json(b): Json<Value>| async move {
                let mut m = m.lock().unwrap();
                m.new_sites = b["choice"].as_str().map(str::to_string);
                Json(access(&m))
            }),
        )
        .route(
            "/v1/access/clients/planloopd",
            post(|State(m): State<Shared>, Json(b): Json<Value>| async move {
                let mut m = m.lock().unwrap();
                let mut refused = Vec::new();
                for p in b["providers"].as_array().unwrap() {
                    let p = p.as_str().unwrap().to_string();
                    if p == DENIED {
                        refused.push(p);
                    } else if !m.providers.contains(&p) {
                        m.providers.push(p);
                    }
                }
                for g in b["models"].as_array().unwrap() {
                    let g = g.as_str().unwrap().to_string();
                    if !m.models.contains(&g) {
                        m.models.push(g);
                    }
                }
                let mut v = access(&m);
                v["refused"] = json!(refused);
                Json(v)
            }),
        )
        .route(
            "/v1/egress/{id}/search",
            post(
                |State(m): State<Shared>, Path(id): Path<String>| async move {
                    answer(&m.lock().unwrap(), &id)
                },
            ),
        )
        .route(
            "/v1/egress/{id}/res/v1/web/search",
            get(
                |State(m): State<Shared>, Path(id): Path<String>| async move {
                    answer(&m.lock().unwrap(), &id)
                },
            ),
        )
        .with_state(mac)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_mac_gets_what_a_key_or_the_doctor_asks_for() {
    use planloopd::web_search::{search, Provider};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mac: Shared = Arc::new(Mutex::new(Mac {
        providers: vec!["openai".into()],
        models: vec!["gpt-*".into()],
        new_sites: None,
        keys: vec!["tavily".into()],
    }));
    let sock = root.join("exeat.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = exeat(mac.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::env::set_var("EXEAT_SOCKET", &sock);

    std::fs::write(
        root.join("config.yaml"),
        "schema: 1\nmodels:\n  default: local/coder\n  aliases:\n    local/coder: { base_url: \"http://127.0.0.1:9/v1\", model: \"mock\" }\nconversations:\n  auto_title: false\n",
    )
    .unwrap();
    let paths = Paths::under(root);
    let remote = Remote::new("127.0.0.1:0", &paths).unwrap();
    let devices = Devices::new(&paths);
    let this_mac = devices.add("This Mac", true).unwrap().token;
    let phone = devices.add("iPhone", false).unwrap().token;
    let listener = tokio::net::TcpListener::bind(remote.addr).await.unwrap();
    let base = Remote::base_url(listener.local_addr().unwrap());
    let socket = paths.socket.clone();
    let (stop, stopped) = oneshot::channel::<()>();
    let handle = tokio::spawn(serve_with(
        ServeOptions {
            paths: paths.clone(),
            home: None,
        },
        Some(RemoteListener {
            listener,
            public_url: None,
            tailscale: no_tailscale(root),
        }),
        async move {
            let _ = stopped.await;
        },
    ));
    for _ in 0..2400 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let http = reqwest::Client::new();
    let call = |method: reqwest::Method, path: &str, token: &str, body: Value| {
        let r = http
            .request(method, format!("{base}{path}"))
            .bearer_auth(token)
            .json(&body);
        async move {
            let r = r.send().await.unwrap();
            let status = r.status().as_u16();
            (status, r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let get = |path: &'static str| call(reqwest::Method::GET, path, &this_mac, Value::Null);

    // What the Doctor offers: only what a saved key or a connection needs.
    let (status, v) = get("/v1/access").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["new_sites"], json!({"now": "ask", "chosen": null}));
    assert_eq!(
        v["update"],
        json!({"providers": ["tavily", "github", "google", "mcp"], "models": false})
    );
    assert_eq!(v["blocked"], json!([]));

    // A key saved by an earlier Kip: the next search allows its service, and works.
    assert_eq!(get("/v1/web-search").await.1["state"], "on");
    let query = json!({"query": "tides"});
    let found = search(Provider::Tavily, &query).await.unwrap();
    assert!(found.contains("High at 9"), "{found}");
    assert_eq!(mac.lock().unwrap().providers, ["openai", "tavily"]);

    // No key, and a service the file denies: said as what they are, with no card promised.
    let no_key = search(Provider::Brave, &query).await.unwrap_err();
    assert!(no_key.contains("isn't set up yet"), "{no_key}");
    mac.lock().unwrap().keys.push("exa".into());
    let blocked = search(Provider::Exa, &query).await.unwrap_err();
    assert!(blocked.contains("blocked by a rule"), "{blocked}");
    for (service, state) in [("exa", "blocked"), ("brave", "no_key"), ("tavily", "on")] {
        let (_, v) = call(
            reqwest::Method::PUT,
            "/v1/web-search",
            &this_mac,
            json!({"provider": service}),
        )
        .await;
        assert_eq!(v, json!({"provider": service, "state": state}));
    }
    assert_eq!(get("/v1/access").await.1["blocked"], json!(["exa"]));

    // A key saved now allows its service and today's models at once.
    let door = get("/v1/devices/this-mac").await.1["sign_in_url"]
        .as_str()
        .unwrap()
        .to_string();
    let r = http
        .put(format!("{door}/v1/keys/openrouter"))
        .bearer_auth(&this_mac)
        .json(&json!({"value": "sk-or-test"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    {
        let m = mac.lock().unwrap();
        assert!(m.providers.iter().any(|p| p == "openrouter"));
        assert!(m.models.iter().any(|g| g == "anthropic/*"));
    }

    // Update brings the rest, and then there is nothing left to offer.
    let (status, v) = call(
        reqwest::Method::POST,
        "/v1/access/update",
        &this_mac,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["update"], json!({"providers": [], "models": false}));

    // New sites: the owner's Mac chooses, a phone only reads.
    for (token, body, want) in [
        (&phone, json!({"choice": "open"}), 403),
        (&this_mac, json!({"choice": "block"}), 400),
        (&this_mac, json!({}), 400),
        (&this_mac, json!({"choice": "open"}), 200),
    ] {
        let (status, v) = call(
            reqwest::Method::PUT,
            "/v1/access/new-sites",
            token,
            body.clone(),
        )
        .await;
        assert_eq!(status, want, "{body}: {v}");
    }
    let (status, _) = call(
        reqwest::Method::POST,
        "/v1/access/update",
        &phone,
        Value::Null,
    )
    .await;
    assert_eq!(status, 403);
    let (status, v) = call(reqwest::Method::GET, "/v1/access", &phone, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(v["new_sites"], json!({"now": "open", "chosen": "open"}));

    let _ = stop.send(());
    let _ = handle.await;
}
