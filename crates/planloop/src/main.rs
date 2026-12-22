//! `planloop`: chat with planloopd, inspect it, write a starter config, validate contract files.

use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

use planloop_client::{default_socket, Client};
use planloop_contract::paths::Paths;
use planloop_contract::{
    validate_config_yaml, validate_front_matter, validate_trace_event, validate_trace_replay,
    FrontMatterKind,
};

const USAGE: &str = "usage:
  planloop --version | --help
  planloop chat [--conv ID] [--alias NAME] [--toolsets files,web] [--workflow auto|code|chat] [MESSAGE...]
                                                           one message, or a prompt loop without MESSAGE
  planloop health | conversations | tools | run RUN_ID | cancel RUN_ID
  planloop models                                          aliases, which are usable now, and exeat egress model lists
  planloop roles                                           resolved coding workflow roles (planner, coder, reviewer, rereviewer)
  planloop approvals                                       what is waiting for you (Planloop tools and exeat)
  planloop approve ID | deny ID                            answer one: tc_… (a Planloop tool) or ap_… (passed to exeat)
  planloop answer ID TEXT...                               answer the model's question (deny ID declines it)
  planloop memory QUERY...                                 search memory through the configured memory server (Musterbook)
  planloop init [--force]                                  write $PLANLOOP_HOME/config.yaml for Ollama, mlx_lm.server and LM Studio
  planloop paths                                           where everything lives
  planloop validate <trace|trace-event|plan|session-summary|config> FILE
env: PLANLOOP_HOME (default ~/Planloop), PLANLOOP_SOCKET, PLANLOOP_CACHE";

pub const DEFAULT_CONFIG: &str = r#"# Planloop model aliases. Never put keys here: frontier models go through exeat's egress, which holds them.
schema: 1
models:
  default: local/coder
  aliases:
    # Ollama: `ollama serve`, then `ollama pull <model>`
    local/coder: { base_url: "http://127.0.0.1:11434/v1", model: "qwen2.5-coder:7b" }
    # mlx_lm.server: `mlx_lm.server --model <repo> --port 8080`
    local/fast:  { base_url: "http://127.0.0.1:8080/v1",  model: "mlx-community/Qwen2.5-7B-Instruct-4bit" }
    # LM Studio: Developer tab, Start Server (port 1234); use the model id it shows
    local/chat:  { base_url: "http://127.0.0.1:1234/v1",  model: "qwen2.5-7b-instruct" }
    # Frontier models through exeat (needs exeat with egress for that provider; see `planloop models`):
    # frontier/claude: { via: exeat, provider: anthropic, model: "claude-sonnet-4-5" }
    # frontier/gpt:    { via: exeat, provider: openai,    model: "gpt-5" }
    # frontier/grok:   { via: exeat, provider: xai,       model: "grok-4" }
    # frontier/gemini: { via: exeat, provider: gemini,    model: "<a Gemini model id from `planloop models`>" }
  fallback: []
# Tools (optional). planloopd starts `trust: host` MCP servers itself, per run.
# Memory writes always wait for you: `planloop approve tc_…` or `planloop deny tc_…`.
# tools:
#   mcp_servers:
#     musterbook:  { command: "musterbook", args: ["mcp"], trust: host }
#     hashmark: { command: "hashmark", args: ["mcp"], trust: host }   # DMG/Homebrew builds
#   approvals: { "musterbook.memory.write": ask }   # allow | ask | deny; memory writes are always at least ask
#   max_steps: 100
#   approval_timeout_secs: 1800
#   toolsets: { mail: ["gmail.*"] }    # add or replace named sets; built in: files, web, exec, delegate, memory, ask, notify
#   default_toolsets: [files, memory, ask, notify]   # what a run gets when it names none; absent: every tool
# The model can always ask you a question (user.ask) or send you a message (user.notify); deny them under approvals.
# Sandboxed work through exeat (socket ~/.exeat/exeat.sock or $EXEAT_SOCKET). No projects, no exeat.run tool.
# exeat:
#   projects: ["/Users/you/code/app"]
#   default_agent: claude # exeat.run's coding agent when the request names none (Claude Code)
#   tools: { project: "/Users/you/code/app" }   # exeat.read/write/edit/glob/grep/exec/web_fetch, run by `exeat mcp`
"#;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let client = Client::new(default_socket());
    let r = match a.as_slice() {
        ["--version" | "-V" | "version"] => {
            println!(
                "planloop {} (schema {})",
                env!("CARGO_PKG_VERSION"),
                planloop_contract::CONTRACT_VERSION
            );
            return ExitCode::SUCCESS;
        }
        ["--help" | "-h" | "help"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ["validate", kind, path] => return validate(kind, path),
        ["chat", rest @ ..] => chat(&client, rest),
        ["health"] => print(client.call("GET", "/v1/health", None)),
        ["tools"] => print(client.call("GET", "/v1/tools", None)),
        ["paths"] => {
            let p = Paths::from_env();
            println!(
                "home    {}\nconfig  {}\nsocket  {}\nindex   {}",
                p.home.display(),
                p.config().display(),
                p.socket.display(),
                p.index().display()
            );
            Ok(())
        }
        ["conversations"] => print(client.call("GET", "/v1/conversations", None)),
        ["run", id] => print(client.call("GET", &format!("/v1/runs/{id}"), None)),
        ["cancel", id] => print(client.call("POST", &format!("/v1/runs/{id}/cancel"), None)),
        ["models"] => print(client.call("GET", "/v1/models", None)),
        ["roles"] => print(client.call("GET", "/v1/workflows/coding", None)),
        ["approvals"] => print(client.call("GET", "/v1/approvals", None)),
        ["approve", id] => print(client.call("POST", &format!("/v1/approvals/{id}/approve"), None)),
        ["deny", id] => print(client.call("POST", &format!("/v1/approvals/{id}/deny"), None)),
        ["answer", id, text @ ..] if !text.is_empty() => print(client.call(
            "POST",
            &format!("/v1/approvals/{id}/answer"),
            Some(&serde_json::json!({"text": text.join(" ")})),
        )),
        ["memory", q @ ..] if !q.is_empty() => print(client.call(
            "GET",
            &format!("/v1/memory/search?q={}", encode(&q.join(" "))),
            None,
        )),
        ["init", rest @ ..] => init(rest.contains(&"--force")),
        _ => Err(USAGE.to_string()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("planloop: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Percent-encode a query value.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn print(v: Result<serde_json::Value, String>) -> Result<(), String> {
    println!("{}", serde_json::to_string_pretty(&v?).unwrap());
    Ok(())
}

fn init(force: bool) -> Result<(), String> {
    let paths = Paths::from_env();
    let root = paths.home.clone();
    let path = paths.config();
    if path.exists() && !force {
        return Err(format!(
            "{} exists; use --force to replace it",
            path.display()
        ));
    }
    assert!(
        validate_config_yaml(DEFAULT_CONFIG).is_empty(),
        "default config must validate"
    );
    for d in ["plans", "sessions"] {
        std::fs::create_dir_all(root.join(d)).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, DEFAULT_CONFIG).map_err(|e| e.to_string())?;
    println!(
        "wrote {}. Edit the model names to ones you have pulled.",
        path.display()
    );
    Ok(())
}

fn chat(client: &Client, rest: &[&str]) -> Result<(), String> {
    let (mut conv, mut alias, mut workflow, mut words) =
        (None::<String>, None::<String>, None::<String>, Vec::new());
    let mut toolsets = None::<Vec<String>>;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match *a {
            "--conv" => conv = it.next().map(|s| s.to_string()),
            "--alias" => alias = it.next().map(|s| s.to_string()),
            "--workflow" => {
                let Some(val) = it.next() else {
                    return Err("--workflow requires a value (auto, code, or chat)".into());
                };
                workflow = Some((*val).to_string());
            }
            "--toolsets" => {
                toolsets = it.next().map(|s| {
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect()
                })
            }
            w => words.push(w),
        }
    }
    // A question is answered here when a person is at the terminal; otherwise with
    // `planloop answer` from another one.
    let interactive = std::io::stdin().is_terminal();
    let send = |conv: Option<&str>, text: &str| -> Result<String, String> {
        let mut out = std::io::stdout();
        let r = client.chat_with_options(
            conv,
            alias.as_deref(),
            toolsets.as_deref(),
            workflow.as_deref(),
            text,
            |t| {
                let _ = out.write_all(t.as_bytes());
                let _ = out.flush();
            },
            |ev| match ev["type"].as_str() {
                Some("workflow.stage") => {
                    let stage = ev["stage"].as_str().unwrap_or("?");
                    let state = ev["state"].as_str().unwrap_or("?");
                    if let Some(a) = ev["alias"].as_str() {
                        eprintln!("[workflow] {stage} {state} ({a})");
                    } else {
                        eprintln!("[workflow] {stage} {state}");
                    }
                }
                Some("workflow.verify") => {
                    let ok = if ev["ok"] == true { "pass" } else { "fail" };
                    eprintln!("[workflow] verify {ok}");
                }
                Some("workflow.review") => {
                    let verdict = ev["review"]["verdict"].as_str().unwrap_or("?");
                    eprintln!("[workflow] review {verdict}");
                }
                Some("workflow.end") => {
                    let status = ev["status"].as_str().unwrap_or("?");
                    eprintln!("[workflow] ended: {status}");
                }
                Some("tool") if ev["state"] == "started" => eprintln!("\n[tool] {} …", ev["tool"].as_str().unwrap_or("?")),
                Some("tool") if ev["state"] == "finished" => {
                    let mark = if ev["ok"] == true { "ok" } else { "failed" };
                    eprintln!("[tool] {} {mark}: {}", ev["tool"].as_str().unwrap_or("?"), ev["summary"].as_str().unwrap_or(""))
                }
                Some("notify") => eprintln!("\n[message] {}", ev["message"].as_str().unwrap_or("")),
                Some("approval")
                    if ev["approval"]["state"] == "pending" && ev["approval"]["kind"] == "question" =>
                {
                    let a = &ev["approval"];
                    let id = a["id"].as_str().unwrap_or("?");
                    eprintln!("\n[question] {}", a["question"].as_str().unwrap_or("?"));
                    let mut line = String::new();
                    if interactive {
                        eprint!("answer› ");
                        let _ = std::io::stderr().flush();
                        let _ = std::io::stdin().lock().read_line(&mut line);
                    }
                    let answer = line.trim();
                    if answer.is_empty() {
                        eprintln!("  in another terminal: planloop answer {id} <your answer>   or   planloop deny {id}");
                    } else if let Err(e) = client.call(
                        "POST",
                        &format!("/v1/approvals/{id}/answer"),
                        Some(&serde_json::json!({"text": answer})),
                    ) {
                        eprintln!("  could not send the answer ({e}); try planloop answer {id} <your answer>");
                    }
                }
                Some("approval") if ev["approval"]["kind"] == "question" => {}
                Some("approval") if ev["approval"]["state"] == "pending" => {
                    let a = &ev["approval"];
                    let id = a["id"].as_str().unwrap_or("?");
                    eprintln!(
                        "[approval needed] {}\n  in another terminal: planloop approve {id}   or   planloop deny {id}",
                        a["label"].as_str().unwrap_or("?")
                    );
                }
                Some("approval") => eprintln!("[approval] {} {}", ev["approval"]["id"].as_str().unwrap_or("?"), ev["approval"]["state"].as_str().unwrap_or("")),
                _ => {}
            },
        )?;
        println!();
        match r.state.as_str() {
            "success" => {}
            "cancelled" => eprintln!("(cancelled)"),
            _ => eprintln!(
                "(run {} ended: {})",
                r.run,
                r.error.as_deref().unwrap_or(&r.state)
            ),
        }
        if conv.is_none() {
            eprintln!("(conversation {}, plan {})", r.conv, r.plan);
        }
        Ok(r.conv)
    };
    if !words.is_empty() {
        send(conv.as_deref(), &words.join(" "))?;
        return Ok(());
    }
    let stdin = std::io::stdin();
    loop {
        eprint!("› ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if stdin
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?
            == 0
        {
            return Ok(());
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "/exit" || line == "/quit" {
            return Ok(());
        }
        conv = Some(send(conv.as_deref(), line)?);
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
