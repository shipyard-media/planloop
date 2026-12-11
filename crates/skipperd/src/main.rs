//! skipperd scaffold (M1). The HTTP/1.1 + JSON + SSE server on the 0600 Unix socket is M2.
//!
//! What exists now: root and path resolution per the contract, so M2 has one place to bind.

mod paths;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = paths::Paths::resolve(std::env::var_os("SHIPYARD_HOME"), std::env::var_os("HOME"));
    match args.first().map(String::as_str) {
        Some("--print-paths") => {
            println!("root    {}", paths.root.display());
            println!("config  {}", paths.config().display());
            println!("socket  {}", paths.socket().display());
            println!("plans   {}", paths.plans().display());
            println!("traces  {}", paths.sessions().display());
            println!("index   {}", paths.index().display());
        }
        Some("--version") => println!(
            "skipperd {} (contract {})",
            env!("CARGO_PKG_VERSION"),
            skipper_contract::CONTRACT_VERSION
        ),
        _ => {
            eprintln!("skipperd {}: scaffold only; the daemon is milestone 2.\nflags: --print-paths, --version", env!("CARGO_PKG_VERSION"));
            std::process::exit(2);
        }
    }
}
