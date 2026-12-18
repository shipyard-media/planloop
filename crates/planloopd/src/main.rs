//! planloopd: `planloopd` serves; `--print-paths`, `--pair`, `devices` and `--version` print
//! and exit.

use planloopd::devices::{device_json, Devices};
use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::tailscale::Tailscale;
use planloopd::{serve_with, Reach, RemoteListener, ServeOptions};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = Paths::from_env();
    match args.first().map(String::as_str) {
        Some("--print-paths") => {
            println!("home    {}", paths.home.display());
            println!("config  {}", paths.config().display());
            println!("plans   {}", paths.plans().display());
            println!("traces  {}", paths.sessions().display());
            println!("socket  {}", paths.socket.display());
            println!("index   {}", paths.index().display());
            return;
        }
        Some("--pair") => {
            // What a phone needs to connect: the address and a kip:// link with a one-time code.
            match Remote::from_env(&paths) {
                Ok(Some(r)) => {
                    // Never the loopback address: behind `tailscale serve`, its https address.
                    let reach = Reach {
                        addr: Some(r.addr),
                        public_url: r.public_url.clone(),
                        tailscale: Tailscale::from_env(),
                    };
                    let url = match reach.url().await {
                        Ok(u) => u,
                        Err(p) => {
                            eprintln!(
                                "planloopd: no address another device can reach: {}",
                                p.message(r.addr.port())
                            );
                            std::process::exit(2);
                        }
                    };
                    let code = match Devices::new(&paths).new_code() {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("planloopd: {e}");
                            std::process::exit(1);
                        }
                    };
                    println!("address {url}");
                    println!("link    {}", planloopd::remote::pair_link(&url, &code.code));
                    println!(
                        "Open the link on the device running Kip within 10 minutes. It works once."
                    );
                    println!("`planloopd devices list` shows paired devices; `planloopd devices remove <id>` removes one.");
                }
                Ok(None) => {
                    eprintln!("planloopd: set PLANLOOP_LISTEN, e.g. PLANLOOP_LISTEN=127.0.0.1:7878 PLANLOOP_PUBLIC_URL=https://<machine>.<tailnet>.ts.net planloopd --pair behind `tailscale serve --bg 7878`, or PLANLOOP_LISTEN=<this computer's Tailscale address>:7878 planloopd --pair");
                    std::process::exit(2);
                }
                Err(e) => {
                    eprintln!("planloopd: {e}");
                    std::process::exit(2);
                }
            }
            return;
        }
        Some("devices") => {
            std::process::exit(devices_command(&paths, &args[1..]));
        }
        Some("--version") => {
            println!(
                "planloopd {} (schema {})",
                env!("CARGO_PKG_VERSION"),
                planloop_contract::CONTRACT_VERSION
            );
            return;
        }
        None => {}
        Some(other) => {
            eprintln!("planloopd: unknown argument {other}\nusage: planloopd [--print-paths | --pair | --version | devices (list | add --name <name> [--admin] | remove <id>)]\nenv: PLANLOOP_HOME (default ~/Planloop), PLANLOOP_SOCKET, PLANLOOP_CACHE, PLANLOOP_LISTEN, PLANLOOP_PUBLIC_URL, PLANLOOP_TAILSCALE");
            std::process::exit(2);
        }
    }
    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        eprintln!("planloopd: shutting down");
    };
    let remote = match Remote::from_env(&paths) {
        Ok(None) => None,
        Ok(Some(r)) => match tokio::net::TcpListener::bind(r.addr).await {
            Ok(listener) => {
                if let Some(u) = &r.public_url {
                    eprintln!("planloopd: devices connect at {u}");
                }
                Some(RemoteListener {
                    listener,
                    public_url: r.public_url,
                    tailscale: Tailscale::from_env(),
                })
            }
            Err(e) => {
                eprintln!("planloopd: bind {}: {e}", r.addr);
                std::process::exit(1);
            }
        },
        Err(e) => {
            eprintln!("planloopd: {e}");
            std::process::exit(1);
        }
    };
    let opts = ServeOptions {
        paths,
        home: std::env::var_os("HOME").map(Into::into),
    };
    if let Err(e) = serve_with(opts, remote, shutdown).await {
        eprintln!("planloopd: {e}");
        std::process::exit(1);
    }
}

/// `planloopd devices list | add --name <name> [--admin] | remove <id>`. Output is JSON, for the
/// Mac app; `add` prints the new device's token, which is shown only this once.
fn devices_command(paths: &Paths, args: &[String]) -> i32 {
    let devices = Devices::new(paths);
    let fail = |e: String| {
        eprintln!("planloopd: {e}");
        1
    };
    match args.first().map(String::as_str) {
        Some("list") | None => match devices.list() {
            Ok(list) => {
                let list: Vec<_> = list.iter().map(device_json).collect();
                println!("{}", serde_json::json!({ "devices": list }));
                0
            }
            Err(e) => fail(e),
        },
        Some("add") => {
            let mut name = None;
            let mut admin = false;
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--name" => name = it.next().cloned(),
                    "--admin" => admin = true,
                    other => return fail(format!("devices add: unknown argument {other}")),
                }
            }
            let Some(name) = name else {
                return fail("devices add needs --name <name>".into());
            };
            match devices.add(&name, admin) {
                Ok(new) => {
                    println!(
                        "{}",
                        serde_json::json!({"device": device_json(&new.device), "token": new.token})
                    );
                    0
                }
                Err(e) => fail(e),
            }
        }
        Some("remove") => match args.get(1) {
            Some(id) => match devices.remove(id) {
                Ok(true) => 0,
                Ok(false) => fail(format!("no paired device {id}")),
                Err(e) => fail(e),
            },
            None => fail("devices remove needs a device id".into()),
        },
        Some(other) => fail(format!(
            "unknown devices command {other}; use list, add or remove"
        )),
    }
}
