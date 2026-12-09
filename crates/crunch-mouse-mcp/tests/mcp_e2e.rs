use std::io::{BufReader, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crunch_mouse_core::OperationMode;
use crunch_mouse_mcp::{serve_stdio, spawn_loopback_http};
use crunch_mouse_win32::{RuntimeConfig, TestWin32App, Win32Runtime};
use serde_json::{json, Value};

fn rpc_roundtrip(runtime: &Win32Runtime, req: Value) -> Value {
    let input = format!("{req}\n");
    let mut output = Vec::new();
    serve_stdio(runtime, BufReader::new(Cursor::new(input)), &mut output).unwrap();
    let out_str = String::from_utf8(output).unwrap();
    serde_json::from_str(out_str.trim()).expect("valid JSON-RPC response")
}

fn parse_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text content");
    serde_json::from_str(text).expect("tool JSON text")
}

#[test]
fn mcp_stdio_end_to_end_lifecycle_and_safety_guards() {
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse MCP E2E Target", 180, 160, 440, 360).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    // 1. initialize & tools/list
    let init = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "crunch-mouse");

    let list_tools = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = list_tools["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19, "must expose all 19 Phase 1 MCP tools");

    // 2. list_windows & get_capabilities
    let list_w = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_windows", "arguments": {}}}),
    );
    let list_w_body = parse_tool_json(&list_w);
    assert_eq!(list_w_body["untrusted_external_data"], true);

    let caps = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "get_capabilities", "arguments": {"window_id": wid_str}}}),
    );
    assert_eq!(parse_tool_json(&caps)["mode"], "STRICT_ISOLATED");

    // 3. create_cursor
    let cur_resp = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "create_cursor", "arguments": {"agent_id": "mcp-agent", "color": "#00B4FF"}}}),
    );
    let cursor_id = parse_tool_json(&cur_resp)["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 4. click BEFORE acquire_window MUST be denied (isError: true).
    let denied_click = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "click",
                "arguments": {
                    "agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str,
                    "x": 100, "y": 210
                }
            }
        }),
    );
    assert_eq!(denied_click["result"]["isError"], true);

    // 5. acquire_window -> screenshot -> valid click -> move window -> stale snapshot click denied!
    let acq = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "acquire_window", "arguments": {"agent_id": "mcp-agent", "window_id": wid_str, "cursor_id": cursor_id}}
        }),
    );
    assert_eq!(parse_tool_json(&acq)["acquired"], true);

    let shot = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {"name": "screenshot", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "target": "window"}}
        }),
    );
    assert_eq!(shot["result"]["content"][1]["type"], "image");
    assert_eq!(shot["result"]["content"][1]["mimeType"], "image/png");
    let shot_meta = parse_tool_json(&shot);
    assert_eq!(shot_meta["untrusted_external_data"], true);
    let snap_id = shot_meta["meta"]["snapshot_id"]
        .as_str()
        .unwrap()
        .to_string();

    let ok_click = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {
                "name": "click",
                "arguments": {
                    "agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str,
                    "x": 0.5, "y": 0.8, "coord_space": "normalized", "snapshot_id": snap_id
                }
            }
        }),
    );
    assert!(ok_click["result"]["isError"].is_null());

    // Move window -> clicking with old snapshot_id MUST be rejected!
    app.move_and_resize(210, 190, 460, 380);
    let stale_click = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": {
                "name": "click",
                "arguments": {
                    "agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str,
                    "x": 0.5, "y": 0.8, "coord_space": "normalized", "snapshot_id": snap_id
                }
            }
        }),
    );
    assert_eq!(stale_click["result"]["isError"], true);
    assert!(
        parse_tool_json(&stale_click)["error"]
            .as_str()
            .unwrap()
            .contains("stale")
    );

    // 6. type_text Japanese + get_ui_tree + invoke_element
    let typed = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {
                "name": "type_text",
                "arguments": {
                    "agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str,
                    "text": "MCP日本語OK"
                }
            }
        }),
    );
    assert!(typed["result"]["isError"].is_null());
    thread::sleep(Duration::from_millis(40));
    assert!(app.edit_text().contains("MCP日本語OK"));

    let ui_tree = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": {"name": "get_ui_tree", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str}}
        }),
    );
    assert_eq!(parse_tool_json(&ui_tree)["untrusted_external_data"], true);

    let inv = rpc_roundtrip(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": {"name": "invoke_element", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "element_id": "name:Invoke Target", "action": "invoke"}}
        }),
    );
    assert!(inv["result"]["isError"].is_null());

    // 7. pause -> action blocked -> resume -> emergency_stop -> action blocked
    rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "pause", "arguments": {"agent_id": "mcp-agent"}}}),
    );
    let paused_mv = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": {"name": "move", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "x": 50, "y": 50}}}),
    );
    assert_eq!(paused_mv["result"]["isError"], true);

    rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 16, "method": "tools/call", "params": {"name": "resume", "arguments": {"agent_id": "mcp-agent"}}}),
    );
    let stop = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 17, "method": "tools/call", "params": {"name": "emergency_stop", "arguments": {"reason": "mcp e2e test"}}}),
    );
    assert_eq!(parse_tool_json(&stop)["emergency_stopped"], true);

    let blocked_after_stop = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 18, "method": "tools/call", "params": {"name": "move", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "x": 50, "y": 50}}}),
    );
    assert_eq!(blocked_after_stop["result"]["isError"], true);

    // 8. get_state, release_window, destroy_cursor
    let state = rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 19, "method": "tools/call", "params": {"name": "get_state", "arguments": {}}}),
    );
    assert_eq!(parse_tool_json(&state)["state"]["emergency_stopped"], true);

    rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 20, "method": "tools/call", "params": {"name": "release_window", "arguments": {"agent_id": "mcp-agent", "window_id": wid_str}}}),
    );
    rpc_roundtrip(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 21, "method": "tools/call", "params": {"name": "destroy_cursor", "arguments": {"cursor_id": cursor_id}}}),
    );
}

#[test]
fn loopback_http_requires_bearer_token_and_binds_localhost() {
    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        ..Default::default()
    }));
    // Empty token rejected.
    assert!(spawn_loopback_http(Arc::clone(&runtime), 0, "".into()).is_err());

    let addr = spawn_loopback_http(Arc::clone(&runtime), 0, "secret-token-xyz".into()).unwrap();
    assert!(addr.ip().is_loopback());

    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();

    // Missing auth header -> 401
    let mut s1 = TcpStream::connect(addr).unwrap();
    write!(
        s1,
        "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
    let mut r1 = String::new();
    s1.read_to_string(&mut r1).unwrap();
    assert!(r1.starts_with("HTTP/1.1 401"));

    // Valid Bearer token -> 200 OK
    let mut s2 = TcpStream::connect(addr).unwrap();
    write!(
        s2,
        "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-xyz\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
    let mut r2 = String::new();
    s2.read_to_string(&mut r2).unwrap();
    assert!(r2.starts_with("HTTP/1.1 200"));
    assert!(r2.contains("\"jsonrpc\":\"2.0\""));
}
