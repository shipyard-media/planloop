//! planloopd: `planloopd` serves; `--print-paths` and `--version` print and exit.

use planloopd::paths::Paths;
use planloopd::{serve, ServeOptions};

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
            eprintln!("planloopd: unknown argument {other}\nusage: planloopd [--print-paths | --version]\nenv: PLANLOOP_HOME (default ~/Planloop), PLANLOOP_SOCKET, PLANLOOP_CACHE");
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
    let opts = ServeOptions {
        paths,
        home: std::env::var_os("HOME").map(Into::into),
    };
    if let Err(e) = serve(opts, shutdown).await {
        eprintln!("planloopd: {e}");
        std::process::exit(1);
    }
}
