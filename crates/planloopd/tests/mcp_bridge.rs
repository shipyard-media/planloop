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
    let sock = root.path().join("search.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    std::env::set_var("EXEAT_SOCKET", sock);
    let app=axum::Router::new().route("/v1/egress/tavily/search",axum::routing::post(||async{axum::Json(json!({"results":[{"title":"Bridge result","url":"https://example.org","content":"test"}]}))}));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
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
    let conv = engine.create_conversation(None).unwrap()["id"]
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

    assert!(listed.iter().any(|t| t["name"] == "web__search"));
    send_json_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"web__search","arguments":{"query":"sample"}}}),
    );
    let search_result = read_json_line(&mut stdout);
    assert_eq!(search_result["result"]["isError"], false);
    assert!(search_result["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Bridge result"));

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

    let (recovered_tb, tool_calls, _) = bridge.stop().await;
    assert_eq!(tool_calls, 6);
    recovered_tb.stop().await;

    drop(engine);
    {
        let mut tf = TraceFile::open(&paths.trace(&conv), &conv).unwrap();
        tf.append(
            &run,
            "run.end",
            json!({"status": "success", "totals": {"input_tokens": 0, "output_tokens": 0, "tool_calls": 6, "ms": 1}}),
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

const MOCK_EXEAT_CONTAINER_PY: &str = r###"#!/usr/bin/env python3
# Mock exeat daemon that runs containerized subscription agy (#101): records each
# POST /v1/sessions body, checks the bridged socket permissions, and plays the role of
# the in-container exeat-mcp-relay by speaking MCP JSON-RPC over the bridge socket.
import json, os, socket, socketserver, stat, sys, threading, http.server

SOCK, RECORD = sys.argv[1], sys.argv[2]
sessions = {}
lock = threading.Lock()

def bridge_roundtrip(path):
    st = os.stat(path)
    d = os.stat(os.path.dirname(path))
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    f = s.makefile("rwb", buffering=0)
    def rpc(msg):
        f.write((json.dumps(msg) + "\n").encode())
        if "id" not in msg:
            return None
        return json.loads(f.readline())
    init = rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mock-container-agy", "version": "1"}}})
    rpc({"jsonrpc": "2.0", "method": "notifications/initialized"})
    tools = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    names = [t["name"] for t in tools["result"]["tools"]]
    w = rpc({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "musterbook__memory__write", "arguments": {"path": "notes/e2e.md", "content": "remembered from mcp bridge e2e"}}})
    r = rpc({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "musterbook__memory__read", "arguments": {"path": "notes/e2e.md"}}})
    f.close(); s.close()
    recalled = json.loads(r["result"]["content"][0]["text"])["content"]
    return {
        "socket_mode": stat.S_IMODE(st.st_mode),
        "dir_mode": stat.S_IMODE(d.st_mode),
        "server_name": init["result"]["serverInfo"]["name"],
        "tools": names,
        "write_error": w["result"]["isError"],
        "recalled": recalled,
    }

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def send(self, code, body, ctype="application/json"):
        if not isinstance(body, (bytes,)):
            body = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        p = self.path.split("?")[0]
        if p == "/v1/health":
            return self.send(200, {"ok": True, "name": "exeat", "capabilities": ["mcp_bridge"], "egress": {"providers": []}})
        if p == "/v1/setup":
            return self.send(200, {"ready": True, "mcp_bridge": True, "agents": [{"name": "agy", "available": False, "auth": "none", "subscription_signed_in": True}, {"name": "claude", "available": True, "auth": "subscription"}]})
        if p == "/v1/addons":
            return self.send(200, {"agents": []})
        if p == "/v1/events":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            try:
                import time
                while True:
                    time.sleep(1)
                    self.wfile.write(b"1\r\n\n\r\n"); self.wfile.flush()
            except Exception:
                pass
            return
        if p == "/v1/sessions":
            with lock:
                rows = [{k: v for k, v in s.items() if k != "log"} for s in sessions.values()]
            return self.send(200, {"sessions": rows})
        if p.startswith("/v1/sessions/") and p.endswith("/log"):
            sid = p.split("/")[3]
            with lock:
                log = sessions.get(sid, {}).get("log", "")
            return self.send(200, log.encode(), "text/plain")
        return self.send(404, {"error": "not found"})
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(n) or b"{}")
        p = self.path.split("?")[0]
        if p == "/v1/sessions":
            with lock:
                sid = "sbx_mcp%04d" % (len(sessions) + 1)
            rec = {"request": body}
            try:
                rec["bridge"] = bridge_roundtrip(body["mcp_bridge_socket"])
                log, code = "Recalled note: %s\n" % rec["bridge"]["recalled"], 0
            except Exception as e:
                rec["error"] = repr(e)
                log, code = "bridge failed: %r\n" % (e,), 1
            with open(RECORD, "w") as fh:
                json.dump(rec, fh)
            with lock:
                sessions[sid] = {"id": sid, "status": "exited", "agent": body.get("agent"), "exit_code": code, "last_line": log.strip(), "log": log}
            return self.send(200, {"id": sid, "status": "running"})
        if p.endswith("/stop"):
            return self.send(200, {"ok": True})
        return self.send(404, {"error": "not found"})

class U(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

if os.path.exists(SOCK):
    os.unlink(SOCK)
U(SOCK, H).serve_forever()
"###;

/// #101: subscription `agy` chat turns run inside an exeat container. The mock exeat records
/// the `POST /v1/sessions` body, checks the per-turn bridge socket is `0666` inside a `0711`
/// dir, and performs a live MCP JSON-RPC round-trip (Musterbook write with approval, then
/// read) over that socket, standing in for the in-container `exeat-mcp-relay`.
#[test]
fn container_agy_mcp_bridge_e2e() {
    let root = tempfile::tempdir().unwrap();
    let home_dir = root.path().join("home");
    let gemini_cfg_dir = home_dir.join(".gemini/config");
    let pl_home = root.path().join("pl_home");
    let sock_path = root.path().join("pl.sock");
    let store_dir = root.path().join("musterbook_store");
    let exeat_sock = root.path().join("exeat.sock");
    let record = root.path().join("exeat_record.json");

    std::fs::create_dir_all(&gemini_cfg_dir).unwrap();
    std::fs::set_permissions(&home_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&pl_home).unwrap();
    std::fs::create_dir_all(&store_dir).unwrap();

    let mcp_cfg_path = gemini_cfg_dir.join("mcp_config.json");
    let initial_mcp_cfg =
        br#"{"theme":"dark","mcpServers":{"existing":{"command":"/usr/bin/true","args":["--ok"]}}}"#;
    std::fs::write(&mcp_cfg_path, initial_mcp_cfg).unwrap();

    let mb_script = root.path().join("mock_musterbook.py");
    write_executable(&mb_script, &mock_musterbook_script(&store_dir));

    let mock_exeat = root.path().join("mock_exeat_container.py");
    std::fs::write(&mock_exeat, MOCK_EXEAT_CONTAINER_PY).unwrap();
    let mut exeat_guard = ChildGuard::new(
        Command::new("python3")
            .arg(&mock_exeat)
            .arg(&exeat_sock)
            .arg(&record)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !exeat_sock.exists() {
        assert!(Instant::now() < deadline, "mock exeat did not start");
        std::thread::sleep(Duration::from_millis(25));
    }

    // A host `agy` that fails loudly if planloopd ever spawns it directly.
    let host_marker = root.path().join("host_agy_spawned");
    let host_agy = root.path().join("host_agy");
    write_executable(
        &host_agy,
        &format!(
            "#!/bin/sh\ntouch '{}'\
exit 97\n",
            host_marker.display()
        ),
    );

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
        .env("PLANLOOP_AGY_BIN", &host_agy)
        .env("EXEAT_SOCKET", &exeat_sock)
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
            "planloopd did not become ready"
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
    assert!(!host_marker.exists(), "host agy must never be spawned");

    let rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let req = &rec["request"];
    assert_eq!(req["agent"], "agy", "{rec}");
    assert_eq!(req["auth"], "subscription", "{rec}");
    assert_eq!(req["mcp_bridge_name"], "planloop", "{rec}");
    let sock = req["mcp_bridge_socket"]
        .as_str()
        .expect("mcp_bridge_socket");
    assert!(sock.starts_with('/'), "{sock}");
    assert!(
        rec.get("error").is_none(),
        "bridge round-trip failed: {rec}"
    );
    assert_eq!(rec["bridge"]["socket_mode"], 0o666, "{rec}");
    assert_eq!(rec["bridge"]["dir_mode"], 0o700, "{rec}");
    assert_eq!(
        rec["bridge"]["dir_mode"].as_u64().unwrap() & 0o077,
        0,
        "no group/other bits on bridge dir: {rec}"
    );
    assert_eq!(rec["bridge"]["server_name"], "planloop", "{rec}");
    let cmd = req["command"].as_array().cloned().unwrap_or_default();
    assert!(
        !cmd.iter()
            .any(|a| a.as_str().is_some_and(|s| s.contains("strict"))),
        "container chat turns must not pass host strict lockdown settings: {cmd:?}"
    );
    assert!(
        cmd.iter()
            .any(|a| a.as_str() == Some("--disable-slash-commands"))
            && cmd.iter().any(|a| a
                .as_str()
                .is_some_and(|s| s.contains("write_file(*)") && s.contains("command(*)"))),
        "container agy chat turns must disable slash commands and deny writes/shell: {cmd:?}"
    );

    // planloopd never edits the host agy MCP config any more.
    assert_eq!(std::fs::read(&mcp_cfg_path).unwrap(), initial_mcp_cfg);

    if let Some(mut c) = daemon_guard.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    if let Some(mut c) = exeat_guard.take() {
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
    assert!(trace_events.iter().any(|e| e["type"] == "memory.write"));
    assert!(trace_events.iter().any(|e| e["type"] == "memory.read"));
}
