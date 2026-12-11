//! skipperd: `skipperd` serves; `--print-paths` and `--version` print and exit.

use skipperd::paths::Paths;
use skipperd::{serve, ServeOptions};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var_os("HOME");
    let paths = Paths::resolve(std::env::var_os("SHIPYARD_HOME"), home.clone());
    match args.first().map(String::as_str) {
        Some("--print-paths") => {
            println!("root    {}", paths.root.display());
            println!("config  {}", paths.config().display());
            println!("socket  {}", paths.socket().display());
            println!("plans   {}", paths.plans().display());
            println!("traces  {}", paths.sessions().display());
            println!("index   {}", paths.index().display());
            return;
        }
        Some("--version") => {
            println!("skipperd {} (contract {})", env!("CARGO_PKG_VERSION"), skipper_contract::CONTRACT_VERSION);
            return;
        }
        None => {}
        Some(other) => {
            eprintln!("skipperd: unknown argument {other}\nusage: skipperd [--print-paths | --version]\nenv: SHIPYARD_HOME (default ~/Shipyard)");
            std::process::exit(2);
        }
    }
    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        eprintln!("skipperd: shutting down");
    };
    let opts = ServeOptions { paths, home: home.map(Into::into) };
    if let Err(e) = serve(opts, shutdown).await {
        eprintln!("skipperd: {e}");
        std::process::exit(1);
    }
}
