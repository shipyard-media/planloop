//! planloopd: `planloopd` serves; `--print-paths` and `--version` print and exit.

use planloopd::paths::Paths;
use planloopd::remote::Remote;
use planloopd::{serve_with, RemoteListener, ServeOptions};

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
            // What a phone needs to connect: the address and a kip:// link with the token.
            match Remote::from_env(&paths) {
                Ok(Some(r)) => {
                    println!("address {}", r.url(r.addr));
                    println!("link    {}", r.pair_link(r.addr));
                    println!("Open the link on the device running Kip, or paste it into Kip's Agent settings.");
                    println!(
                        "To revoke every paired device, delete {} and restart planloopd.",
                        planloopd::remote::token_path(&paths).display()
                    );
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
            eprintln!("planloopd: unknown argument {other}\nusage: planloopd [--print-paths | --pair | --version]\nenv: PLANLOOP_HOME (default ~/Planloop), PLANLOOP_SOCKET, PLANLOOP_CACHE, PLANLOOP_LISTEN, PLANLOOP_PUBLIC_URL");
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
                    token: r.token,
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
