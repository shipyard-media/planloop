//! `skipper` CLI. M1: contract validation only. `skipper chat` arrives in M2.

use std::process::ExitCode;

use skipper_contract::{
    validate_config_yaml, validate_front_matter, validate_trace_event, validate_trace_replay,
    FrontMatterKind,
};

const USAGE: &str =
    "usage: skipper validate <trace|trace-event|plan|session-summary|config> <file>\n\
       skipper chat        (not implemented yet: milestone 2)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["validate", kind, path] => validate(kind, path),
        ["chat", ..] => {
            eprintln!("skipper chat is milestone 2; skipperd does not serve yet");
            ExitCode::from(2)
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn validate(kind: &str, path: &str) -> ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{path}: {e}");
            return ExitCode::from(2);
        }
    };
    let problems: Vec<String> = match kind {
        "trace" => validate_trace_replay(&text)
            .iter()
            .map(|v| v.to_string())
            .collect(),
        "trace-event" => match serde_json::from_str(&text) {
            Ok(v) => validate_trace_event(&v),
            Err(e) => vec![format!("not valid JSON: {e}")],
        },
        "plan" => validate_front_matter(FrontMatterKind::Plan, &text),
        "session-summary" => validate_front_matter(FrontMatterKind::SessionSummary, &text),
        "config" => validate_config_yaml(&text),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if problems.is_empty() {
        println!("{path}: ok");
        ExitCode::SUCCESS
    } else {
        for p in &problems {
            eprintln!("{path}: {p}");
        }
        ExitCode::FAILURE
    }
}
