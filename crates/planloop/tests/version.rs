//! `planloop --version` and `--help` work without a daemon.

use std::process::Command;

fn planloop(arg: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_planloop"))
        .arg(arg)
        .env("PLANLOOP_SOCKET", "/nonexistent/planloop.sock")
        .output()
        .unwrap();
    assert!(out.status.success(), "planloop {arg} failed: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn version_prints_package_version() {
    for arg in ["--version", "-V"] {
        assert_eq!(
            planloop(arg).trim(),
            format!("planloop {} (schema 1)", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn help_prints_usage() {
    assert!(planloop("--help").starts_with("usage:"));
}
