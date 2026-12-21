//! End-to-end integration tests for the `planloopd mcp-bridge` stdio-to-Unix-socket
//! MCP bridge and host `agy` lockdown + MCP tool execution.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use planloop_client::Client;
use planloop_contract::validate_trace_replay;
use planloopd::config;
use planloopd::engine::{Engine, PlanView};
use planloopd::mcp_bridge::McpBridgeServer;
use planloopd::paths::Paths;
use planloopd::plan::PlanDoc;
use planloopd::tools::Toolbox;
use planloopd::trace::TraceFile;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn mock_musterbook_script(store_dir: &Path) -> String {
    let store_json = serde_json::to_string(&store_dir.to_string_lossy()).unwrap();
    format!(
        r#"#!/usr/bin/env python3
import json
import os
import pathlib
import sys

STORE = pathlib.Path({store_json})
STORE.mkdir(parents=True, exist_ok=True)

def safe_target(rel: str) -> pathlib.Path:
    rel = rel.lstrip("/")
    if not rel or ".." in pathlib.PurePosixPath(rel).parts:
        raise ValueError(f"bad path: {{rel}}")
    return STORE / rel

def reply(req_id, result=None, error=None):
    msg = {{"jsonrpc": "2.0", "id": req_id}}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    method = req.get("method")
    req_id = req.get("id")
    if req_id is None or method == "notifications/initialized":
        continue
    if method == "initialize":
        reply(req_id, {{
            "protocolVersion": "2025-06-18",
            "capabilities": {{"tools": {{}}}},
            "serverInfo": {{"name": "musterbook", "version": "0.1.0"}},
            "instructions": "Use memory__read and memory__write to persist and recall notes."
        }})
    elif method == "tools/list":
        reply(req_id, {{
            "tools": [
                {{
                    "name": "memory.read",
                    "description": "Read a memory note.",
                    "inputSchema": {{
                        "type": "object",
                        "properties": {{"path": {{"type": "string"}}}},
                        "required": ["path"]
                    }},
                    "annotations": {{"readOnlyHint": True, "idempotentHint": True}}
                }},
                {{
                    "name": "memory.write",
                    "description": "Write a memory note.",
                    "inputSchema": {{
                        "type": "object",
                        "properties": {{
                            "path": {{"type": "string"}},
                            "content": {{"type": "string"}}
                        }},
                        "required": ["path", "content"]
                    }},
                    "annotations": {{"readOnlyHint": False}}
                }},
                {{
                    "name": "memory.delete",
                    "description": "Delete a memory note.",
                    "inputSchema": {{
                        "type": "object",
                        "properties": {{"path": {{"type": "string"}}}},
                        "required": ["path"]
                    }},
                    "annotations": {{"readOnlyHint": False}}
                }}
            ]
        }})
    elif method == "tools/call":
        params = req.get("params") or {{}}
        name = params.get("name")
        args = params.get("arguments") or {{}}
        try:
            if name == "memory.read":
                p = args["path"]
                target = safe_target(p)
                text = target.read_text(encoding="utf-8")
                payload = {{"id": "mem_01J00000000000000000000001", "path": p, "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "content": text}}
                reply(req_id, {{"content": [{{"type": "text", "text": json.dumps(payload)}}], "isError": False}})
            elif name == "memory.write":
                p = args["path"]
                content = args["content"]
                target = safe_target(p)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
                payload = {{"id": "mem_01J00000000000000000000001", "path": p, "hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
                reply(req_id, {{"content": [{{"type": "text", "text": json.dumps(payload)}}], "isError": False}})
            elif name == "memory.delete":
                p = args["path"]
                target = safe_target(p)
                if target.exists():
                    target.unlink()
                reply(req_id, {{"content": [{{"type": "text", "text": json.dumps({{"deleted": p}})}}], "isError": False}})
            else:
                reply(req_id, {{"content": [{{"type": "text", "text": f"unknown tool: {{name}}"}}], "isError": True}})
        except Exception as exc:
            reply(req_id, {{"content": [{{"type": "text", "text": str(exc)}}], "isError": True}})
    else:
        reply(req_id, error={{"code": -32601, "message": "method not found"}})
"#
    )
}

fn mock_agy_script(observed_path: &Path) -> String {
    let observed_json = serde_json::to_string(&observed_path.to_string_lossy()).unwrap();
    format!(
        r#"#!/usr/bin/env python3
import json
import os
import pathlib
import subprocess
import sys

if sys.argv[1:] == ["models"]:
    sys.stdout.write("gemini-4-neon-medium\tGemini Neon (Medium)\n")
    sys.stdout.flush()
    sys.exit(0)

prompt = sys.stdin.read()
argv = sys.argv[1:]

if "--no-server" not in argv:
    sys.stderr.write(f"missing --no-server in {{argv}}\n")
    sys.exit(11)
if "--sandbox" not in argv:
    sys.stderr.write(f"missing --sandbox in {{argv}}\n")
    sys.exit(12)
if any("dangerously-skip-permissions" in a for a in argv):
    sys.stderr.write(f"forbidden --dangerously-skip-permissions in {{argv}}\n")
    sys.exit(13)

settings_args = [a for a in argv if a.startswith("--settings=")]
if len(settings_args) != 1:
    sys.stderr.write(f"expected --settings=<path> in {{argv}}\n")
    sys.exit(14)
settings_path = pathlib.Path(settings_args[0].split("=", 1)[1])
settings_mode = os.stat(settings_path).st_mode & 0o777
if settings_mode != 0o600:
    sys.stderr.write(f"settings file mode expected 0600, got {{oct(settings_mode)}}\n")
    sys.exit(15)
settings_json = json.loads(settings_path.read_text(encoding="utf-8"))

home = pathlib.Path(os.environ["HOME"])
mcp_cfg_path = home / ".gemini" / "config" / "mcp_config.json"
mcp_cfg = json.loads(mcp_cfg_path.read_text(encoding="utf-8"))

observed = {{
    "argv": argv,
    "prompt": prompt,
    "settings_mode": settings_mode,
    "settings_json": settings_json,
    "mcp_cfg": mcp_cfg,
    "has_planloop_bridge_bin_env": "PLANLOOP_MCP_BRIDGE_BIN" in os.environ,
    "has_exeat_socket_env": "EXEAT_SOCKET" in os.environ,
}}
pathlib.Path({observed_json}).write_text(json.dumps(observed), encoding="utf-8")

planloop_srv = mcp_cfg["mcpServers"]["planloop"]
bridge = subprocess.Popen(
    [planloop_srv["command"], *planloop_srv["args"]],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)

def rpc(msg_id, method, params=None):
    frame = {{"jsonrpc": "2.0", "id": msg_id, "method": method}}
    if params is not None:
        frame["params"] = params
    bridge.stdin.write(json.dumps(frame) + "\n")
    bridge.stdin.flush()
    line = bridge.stdout.readline()
    if not line:
        raise RuntimeError(f"bridge closed stdout before reply for {{method}}")
    return json.loads(line)

init_resp = rpc(1, "initialize", {{
    "protocolVersion": "2025-06-18",
    "capabilities": {{}},
    "clientInfo": {{"name": "mock-agy", "version": "1.0"}},
}})
if init_resp["result"]["serverInfo"]["name"] != "planloop":
    raise RuntimeError(f"unexpected serverInfo: {{init_resp}}")

bridge.stdin.write(json.dumps({{"jsonrpc": "2.0", "method": "notifications/initialized"}}) + "\n")
bridge.stdin.flush()

ping_resp = rpc(2, "ping", {{}})
if ping_resp["result"] != {{}}:
    raise RuntimeError(f"unexpected ping: {{ping_resp}}")

list_resp = rpc(3, "tools/list", {{}})
tool_names = [t["name"] for t in list_resp["result"]["tools"]]
if "musterbook__memory__write" not in tool_names or "musterbook__memory__read" not in tool_names:
    raise RuntimeError(f"missing musterbook tools in {{tool_names}}")

write_resp = rpc(4, "tools/call", {{
    "name": "musterbook__memory__write",
    "arguments": {{"path": "notes/e2e.md", "content": "remembered from mcp bridge e2e"}}
}})
if write_resp["result"]["isError"]:
    raise RuntimeError(f"memory.write failed: {{write_resp}}")

read_resp = rpc(5, "tools/call", {{
    "name": "musterbook__memory__read",
    "arguments": {{"path": "notes/e2e.md"}}
}})
if read_resp["result"]["isError"]:
    raise RuntimeError(f"memory.read failed: {{read_resp}}")

read_payload = json.loads(read_resp["result"]["content"][0]["text"])
recalled = read_payload["content"]

bridge.stdin.close()
rc = bridge.wait(timeout=10)
stderr_out = bridge.stderr.read()
if rc != 0:
    raise RuntimeError(f"mcp-bridge exited {{rc}}: {{stderr_out}}")

sys.stdout.write(f"Recalled note: {{recalled}}\n")
sys.stdout.flush()
"#
    )
}

fn read_json_line(reader: &mut BufReader<std::process::ChildStdout>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "unexpected EOF from mcp-bridge stdout");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON-RPC line {line:?}: {e}"))
}

fn send_json_line(stdin: &mut std::process::ChildStdin, v: &Value) {
    let mut s = v.to_string();
    s.push('\n');
    stdin.write_all(s.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_stdio_mcp_bridge_e2e() {
    let root = tempfile::tempdir().unwrap();
    let pl_home = root.path().join("pl_home");
    let project_dir = root.path().join("project");
    let store_dir = root.path().join("musterbook_store");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::write(project_dir.join("report.txt"), "quarterly summary").unwrap();
    std::fs::write(store_dir.join("existing.md"), "existing note content").unwrap();

    let mb_script = root.path().join("mock_musterbook.py");
    write_executable(&mb_script, &mock_musterbook_script(&store_dir));

    let cfg_yaml = format!(
        r#"schema: 1
models:
  default: local/dummy
  aliases:
    local/dummy:
      base_url: "http://127.0.0.1:11434/v1"
      model: dummy
exeat:
  projects:
    - {}
tools:
  mcp_servers:
    musterbook:
      command: {}
      args: []
      trust: host
  approvals:
    musterbook.memory.read: allow
    musterbook.memory.write: ask
    musterbook.memory.delete: allow
    user.send_file: allow
"#,
        serde_json::to_string(&project_dir.to_string_lossy()).unwrap(),
        serde_json::to_string(&mb_script.to_string_lossy()).unwrap(),
    );
    std::fs::create_dir_all(&pl_home).unwrap();
    std::fs::write(pl_home.join("config.yaml"), &cfg_yaml).unwrap();

    let paths = Paths::under(&pl_home);
    let cfg_open = config::load(&paths.config()).unwrap();

    // Verify Toolbox::open omits tools whose policy is deny.
    let mut cfg_with_deny = cfg_open.clone();
    cfg_with_deny
        .tools
        .approvals
        .insert("musterbook.memory.delete".into(), "deny".into());
    let deny_tb = Toolbox::open(&cfg_with_deny).await;
    assert!(!deny_tb
        .mcp_tool_defs()
        .iter()
        .any(|t| t["name"] == "musterbook__memory__delete"));
    deny_tb.stop().await;

    // Open toolbox with delete present, then pass cfg_with_deny into the bridge so
    // calling musterbook__memory__delete exercises Policy::Deny inside Engine::exec_tool.
    let mut toolbox = Toolbox::open(&cfg_open).await;
    let engine = Engine::open(paths.clone()).unwrap();
    let conv = engine.create_conversation().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let run = "run_01MCPBRIDGE001".to_string();
    let doc = PlanDoc::create(&paths, &conv, &run, "Direct stdio bridge test").unwrap();

    {
        let mut tf = TraceFile::open(&paths.trace(&conv), &conv).unwrap();
        tf.append(
            &run,
            "run.start",
            json!({"alias": "local/dummy", "plan": doc.rel}),
        )
        .unwrap();
    }

    let cancel = CancellationToken::new();
    let bridge = McpBridgeServer::start(
        std::sync::Arc::clone(&engine),
        conv.clone(),
        run.clone(),
        &mut toolbox,
        Some(PlanView::new(&doc.rel, "s1")),
        Some(cfg_with_deny),
        cancel.clone(),
    )
    .unwrap();
    assert!(toolbox.is_empty(), "toolbox moved into bridge");

    let child = Command::new(env!("CARGO_BIN_EXE_planloopd"))
        .args(["mcp-bridge", "--socket"])
        .arg(bridge.socket_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child_guard = ChildGuard::new(child);
    let child_ref = child_guard.0.as_mut().unwrap();
    let mut stdin = child_ref.stdin.take().unwrap();
    let mut stdout = BufReader::new(child_ref.stdout.take().unwrap());

    // 1. initialize + notifications/initialized + ping + tools/list
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
        }),
    );
    let init = read_json_line(&mut stdout);
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "planloop");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("musterbook"));

    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    );
    let ping = read_json_line(&mut stdout);
    assert_eq!(ping, json!({"jsonrpc": "2.0", "id": 2, "result": {}}));

    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    );
    let list = read_json_line(&mut stdout);
    let listed = list["result"]["tools"].as_array().unwrap();
    let read_def = listed
        .iter()
        .find(|t| t["name"] == "musterbook__memory__read")
        .unwrap();
    assert_eq!(read_def["annotations"]["readOnlyHint"], true);
    assert!(listed.iter().any(|t| t["name"] == "user__send_file"));

    // 2. Musterbook read (allow)
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "musterbook__memory__read", "arguments": {"path": "existing.md"}}
        }),
    );
    let read_res = read_json_line(&mut stdout);
    assert_eq!(read_res["id"], 4);
    assert_eq!(read_res["result"]["isError"], false);
    assert!(read_res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("existing note content"));

    // 3. Musterbook write (ask -> pending approval -> non-blocking ping -> approve -> writes)
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "musterbook__memory__write", "arguments": {"path": "approved.md", "content": "approved note body"}}
        }),
    );
    let ap_deadline = Instant::now() + Duration::from_secs(10);
    let ap_id = loop {
        let list = engine.list_approvals().await;
        if let Some(ap) = list["approvals"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["tool"] == "musterbook.memory.write"))
        {
            break ap["id"].as_str().unwrap().to_string();
        }
        assert!(
            Instant::now() < ap_deadline,
            "timed out waiting for pending write approval"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };

    // Ping while tools/call is blocked on approval: must reply immediately!
    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 99, "method": "ping"}),
    );
    let ping_during_ask = read_json_line(&mut stdout);
    assert_eq!(
        ping_during_ask,
        json!({"jsonrpc": "2.0", "id": 99, "result": {}})
    );

    engine.decide_approval(&ap_id, true).await.unwrap();
    let write_ok = read_json_line(&mut stdout);
    assert_eq!(write_ok["id"], 5);
    assert_eq!(write_ok["result"]["isError"], false);
    assert_eq!(
        std::fs::read_to_string(store_dir.join("approved.md")).unwrap(),
        "approved note body"
    );

    // 4. Musterbook write denied (ask -> deny -> isError: true, no write)
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "musterbook__memory__write", "arguments": {"path": "denied.md", "content": "never written"}}
        }),
    );
    let ap_deny_deadline = Instant::now() + Duration::from_secs(10);
    let ap_deny_id = loop {
        let list = engine.list_approvals().await;
        if let Some(ap) = list["approvals"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["tool"] == "musterbook.memory.write"))
        {
            break ap["id"].as_str().unwrap().to_string();
        }
        assert!(
            Instant::now() < ap_deny_deadline,
            "timed out waiting for pending deny approval"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    engine.decide_approval(&ap_deny_id, false).await.unwrap();
    let write_denied = read_json_line(&mut stdout);
    assert_eq!(write_denied["id"], 6);
    assert_eq!(write_denied["result"]["isError"], true);
    assert!(!store_dir.join("denied.md").exists());

    // 5. Denied tool (deny -> policy refusal)
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "musterbook__memory__delete", "arguments": {"path": "existing.md"}}
        }),
    );
    let delete_denied = read_json_line(&mut stdout);
    assert_eq!(delete_denied["id"], 7);
    assert_eq!(delete_denied["result"]["isError"], true);
    assert!(delete_denied["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("turned off by the user's config"));
    assert!(store_dir.join("existing.md").exists());

    // 6. user.send_file
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {"name": "user__send_file", "arguments": {"path": "report.txt", "caption": "Quarterly report"}}
        }),
    );
    let send_res = read_json_line(&mut stdout);
    assert_eq!(send_res["id"], 8);
    assert_eq!(send_res["result"]["isError"], false);
    assert!(send_res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Sent report.txt"));

    // 7. Unknown method (-32601) and invalid params (-32602)
    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 9, "method": "unknown/method"}),
    );
    assert_eq!(read_json_line(&mut stdout)["error"]["code"], -32601);

    send_json_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": ""}}),
    );
    assert_eq!(read_json_line(&mut stdout)["error"]["code"], -32602);

    // Clean EOF exit
    drop(stdin);
    drop(stdout);
    let output = child_guard.take().unwrap().wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "mcp-bridge exited {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (recovered_tb, tool_calls) = bridge.stop().await;
    assert_eq!(tool_calls, 5);
    recovered_tb.stop().await;

    drop(engine);
    {
        let mut tf = TraceFile::open(&paths.trace(&conv), &conv).unwrap();
        tf.append(
            &run,
            "run.end",
            json!({"status": "success", "totals": {"input_tokens": 0, "output_tokens": 0, "tool_calls": 5, "ms": 1}}),
        )
        .unwrap();
    }

    let trace_text = std::fs::read_to_string(paths.trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_text);
    assert!(violations.is_empty(), "trace violations: {violations:?}");

    let events: Vec<Value> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(events.iter().any(|e| e["type"] == "approval.requested"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "approval.resolved" && e["state"] == "approved"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "approval.resolved" && e["state"] == "denied"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "tool.call" && e["tool"] == "musterbook.memory.write"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "tool.result" && e["ok"] == true));
    assert!(events.iter().any(|e| e["type"] == "memory.read"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "memory.write" && e["path"] == "approved.md"));
    assert!(events.iter().any(|e| e["type"] == "file"));
}

#[test]
fn host_agy_lockdown_and_mcp_bridge_e2e() {
    let root = tempfile::tempdir().unwrap();
    let home_dir = root.path().join("home");
    let gemini_cfg_dir = home_dir.join(".gemini/config");
    let pl_home = root.path().join("pl_home");
    let sock_path = root.path().join("pl.sock");
    let store_dir = root.path().join("musterbook_store");
    let observed_path = root.path().join("agy_observed.json");

    std::fs::create_dir_all(&gemini_cfg_dir).unwrap();
    std::fs::set_permissions(&home_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&pl_home).unwrap();
    std::fs::create_dir_all(&store_dir).unwrap();

    let mcp_cfg_path = gemini_cfg_dir.join("mcp_config.json");
    let initial_mcp_cfg =
        br#"{"theme":"dark","mcpServers":{"existing":{"command":"/usr/bin/true","args":["--ok"]}}}"#;
    std::fs::write(&mcp_cfg_path, initial_mcp_cfg).unwrap();
    std::fs::set_permissions(&mcp_cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mb_script = root.path().join("mock_musterbook.py");
    write_executable(&mb_script, &mock_musterbook_script(&store_dir));

    let agy_script = root.path().join("mock_agy.py");
    write_executable(&agy_script, &mock_agy_script(&observed_path));

    let cfg_yaml = format!(
        r#"schema: 1
models:
  default: local/dummy
  aliases:
    local/dummy:
      base_url: "http://127.0.0.1:11434/v1"
      model: dummy
tools:
  mcp_servers:
    musterbook:
      command: {}
      args: []
      trust: host
"#,
        serde_json::to_string(&mb_script.to_string_lossy()).unwrap(),
    );
    std::fs::write(pl_home.join("config.yaml"), &cfg_yaml).unwrap();

    let daemon = Command::new(env!("CARGO_BIN_EXE_planloopd"))
        .env("HOME", &home_dir)
        .env("PLANLOOP_HOME", &pl_home)
        .env("PLANLOOP_SOCKET", &sock_path)
        .env("PLANLOOP_AGY_BIN", &agy_script)
        .env("PLANLOOP_MCP_BRIDGE_BIN", env!("CARGO_BIN_EXE_planloopd"))
        .env("EXEAT_SOCKET", root.path().join("nonexistent-exeat.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut daemon_guard = ChildGuard::new(daemon);

    let client = Client::new(&sock_path);
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if client.call("GET", "/v1/health", None).is_ok() {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "planloopd did not become ready on {}",
            sock_path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let conv = client.create_conversation().unwrap();
    let events = client.events(&format!("conv={conv}")).unwrap();
    let started = client
        .call(
            "POST",
            &format!("/v1/conversations/{conv}/messages"),
            Some(&json!({"content": "Save and recall a note", "alias": "agent/agy"})),
        )
        .unwrap();
    let run = started["run"].as_str().unwrap().to_string();

    let mut approved_write = false;
    let mut final_reply = String::new();
    let mut run_ended = false;
    for ev in events {
        let ev = ev.unwrap();
        if ev["run"] != json!(run) && ev["run"]["id"] != json!(run) {
            continue;
        }
        match ev["type"].as_str() {
            Some("approval") => {
                if ev["approval"]["state"] == "pending"
                    && ev["approval"]["tool"] == "musterbook.memory.write"
                {
                    let ap_id = ev["approval"]["id"].as_str().unwrap();
                    client
                        .call(
                            "POST",
                            &format!("/v1/approvals/{ap_id}/approve"),
                            Some(&json!({})),
                        )
                        .unwrap();
                    approved_write = true;
                }
            }
            Some("message") => {
                if let Some(c) = ev["content"].as_str() {
                    final_reply = c.to_string();
                }
            }
            Some("run") => {
                let state = ev["run"]["state"].as_str().unwrap_or("");
                if state != "running" && state != "queued" {
                    assert_eq!(state, "success", "run failed: {ev}");
                    run_ended = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(run_ended, "event stream closed before run ended");
    assert!(
        approved_write,
        "musterbook.memory.write approval was not enforced"
    );
    assert!(
        final_reply.contains("remembered from mcp bridge e2e"),
        "expected recalled note in reply: {final_reply:?}"
    );

    // Pre-existing ~/.gemini/config/mcp_config.json restored byte-for-byte with 0600 perms.
    assert_eq!(std::fs::read(&mcp_cfg_path).unwrap(), initial_mcp_cfg);
    assert_eq!(
        std::fs::metadata(&mcp_cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Verify what mock_agy observed during the turn.
    let observed: Value = serde_json::from_slice(&std::fs::read(&observed_path).unwrap()).unwrap();
    assert_eq!(observed["has_planloop_bridge_bin_env"], false);
    assert_eq!(observed["has_exeat_socket_env"], false);
    assert_eq!(observed["settings_mode"], 0o600);
    let mut expected_deny = vec![json!("command(*)"), json!("write_file(*)")];
    for rel in planloopd::mcp_bridge::CHAT_SENSITIVE_HOME_PATHS {
        expected_deny.push(json!(format!(
            "read_file({})",
            home_dir.join(rel).display()
        )));
    }
    assert_eq!(
        observed["settings_json"],
        json!({
            "toolPermission": "proceed-in-sandbox",
            "permissions": {
                "allow": ["mcp(planloop/*)"],
                "deny": expected_deny,
            }
        })
    );
    assert_eq!(observed["mcp_cfg"]["theme"], "dark");
    assert_eq!(
        observed["mcp_cfg"]["mcpServers"]["existing"]["command"],
        "/usr/bin/true"
    );
    assert!(observed["mcp_cfg"]["mcpServers"]["planloop"]["command"].is_string());

    // Stop daemon cleanly before inspecting trace on disk.
    if let Some(mut c) = daemon_guard.take() {
        let _ = c.kill();
        let _ = c.wait();
    }

    let trace_text = std::fs::read_to_string(Paths::under(&pl_home).trace(&conv)).unwrap();
    let violations = validate_trace_replay(&trace_text);
    assert!(violations.is_empty(), "trace violations: {violations:?}");

    let trace_events: Vec<Value> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(trace_events
        .iter()
        .any(|e| e["type"] == "approval.requested"));
    assert!(trace_events
        .iter()
        .any(|e| e["type"] == "approval.resolved" && e["state"] == "approved"));
    assert!(
        trace_events
            .iter()
            .filter(|e| e["type"] == "tool.call")
            .count()
            >= 2,
        "{trace_events:?}"
    );
    assert!(
        trace_events
            .iter()
            .filter(|e| e["type"] == "tool.result" && e["ok"] == true)
            .count()
            >= 2,
        "{trace_events:?}"
    );
    assert!(
        trace_events.iter().any(|e| e["type"] == "memory.write"),
        "trace_events: {trace_events:#?}"
    );
    assert!(trace_events.iter().any(|e| e["type"] == "memory.read"));
    let run_end = trace_events
        .iter()
        .find(|e| e["type"] == "run.end")
        .unwrap();
    assert!(
        run_end["totals"]["tool_calls"].as_u64().unwrap_or(0) >= 2,
        "{run_end}"
    );
}
