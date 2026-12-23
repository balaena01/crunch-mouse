#![cfg(windows)]

use std::io::{BufReader, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

fn serialize_mcp_e2e_test() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

use crunch_mouse_core::OperationMode;
use crunch_mouse_mcp::{handle_jsonrpc_message, serve_stdio, spawn_loopback_http};
use crunch_mouse_win32::{RuntimeConfig, TestWin32App, Win32Runtime};
use serde_json::{json, Value};

fn rpc_call(runtime: &Win32Runtime, req: Value) -> Value {
    handle_jsonrpc_message(runtime, &req).expect("JSON-RPC response")
}

fn parse_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text content");
    serde_json::from_str(text).expect("tool JSON text")
}

#[test]
fn mcp_stdio_end_to_end_lifecycle_and_safety_guards() {
    let _serial = serialize_mcp_e2e_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse MCP E2E Target", 180, 160, 440, 360).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    // 1. initialize & tools/list (19 Phase 1 + 7 Phase 2 = 26 tools)
    let init = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "crunch-mouse");

    let list_tools = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = list_tools["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 37, "must expose all 19 Phase 1 + 7 Phase 2 + 5 Phase 3 + 5 Phase 4 + 1 S1 MCP tools");

    // 2. list_windows & get_capabilities
    let list_w = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_windows", "arguments": {}}}),
    );
    let list_w_body = parse_tool_json(&list_w);
    assert_eq!(list_w_body["untrusted_external_data"], true);

    let caps = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "get_capabilities", "arguments": {"window_id": wid_str}}}),
    );
    assert_eq!(parse_tool_json(&caps)["mode"], "STRICT_ISOLATED");

    // 3. create_cursor
    let cur_resp = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "create_cursor", "arguments": {"agent_id": "mcp-agent", "color": "#00B4FF"}}}),
    );
    let cursor_id = parse_tool_json(&cur_resp)["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 4. click BEFORE acquire_window MUST be denied (isError: true).
    let denied_click = rpc_call(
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
    let acq = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "acquire_window", "arguments": {"agent_id": "mcp-agent", "window_id": wid_str, "cursor_id": cursor_id}}
        }),
    );
    assert_eq!(parse_tool_json(&acq)["acquired"], true);

    let shot = rpc_call(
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

    let ok_click = rpc_call(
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
    let stale_click = rpc_call(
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
    assert!(parse_tool_json(&stale_click)["error"]
        .as_str()
        .unwrap()
        .contains("stale"));

    // 6. type_text Japanese + sensitive redaction check via get_audit_log
    let typed = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {
                "name": "type_text",
                "arguments": {
                    "agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str,
                    "text": "MCP日本語OK", "sensitive": true, "verify": true
                }
            }
        }),
    );
    assert!(typed["result"]["isError"].is_null());
    thread::sleep(Duration::from_millis(40));
    assert!(app.edit_text().contains("MCP日本語OK"));

    // Phase 2 MCP tools: get_audit_log, get_events, get_locks, acquire_resource, set_resume_policy, list_dialogs
    let audit = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 110, "method": "tools/call", "params": {"name": "get_audit_log", "arguments": {"limit": 20}}}),
    );
    let audit_str = audit["result"]["content"][0]["text"].as_str().unwrap();
    assert!(audit_str.contains("[REDACTED]"));
    assert!(!audit_str.contains("MCP日本語OK"));

    let events = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 111, "method": "tools/call", "params": {"name": "get_events", "arguments": {"limit": 50}}}),
    );
    assert!(parse_tool_json(&events)["count"].as_u64().unwrap() > 0);

    // STRICT_ISOLATED rejects physical_input lock via acquire_resource.
    let phys_denied = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 112, "method": "tools/call", "params": {"name": "acquire_resource", "arguments": {"agent_id": "mcp-agent", "resource_kind": "physical_input"}}}),
    );
    assert_eq!(phys_denied["result"]["isError"], true);

    let locks = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 113, "method": "tools/call", "params": {"name": "get_locks", "arguments": {}}}),
    );
    assert!(parse_tool_json(&locks)["count"].as_u64().unwrap() >= 1);

    let pol = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 114, "method": "tools/call", "params": {"name": "set_resume_policy", "arguments": {"agent_id": "mcp-agent", "policy": "explicit_resume"}}}),
    );
    assert!(pol["result"]["isError"].is_null());

    let dlgs = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 115, "method": "tools/call", "params": {"name": "list_dialogs", "arguments": {"parent_window_id": wid_str}}}),
    );
    assert_eq!(parse_tool_json(&dlgs)["untrusted_external_data"], true);

    // 7. get_ui_tree + invoke_element
    let ui_tree = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": {"name": "get_ui_tree", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str}}
        }),
    );
    assert_eq!(parse_tool_json(&ui_tree)["untrusted_external_data"], true);

    let inv = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": {"name": "invoke_element", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "element_id": "name:Invoke Target", "action": "invoke"}}
        }),
    );
    assert!(inv["result"]["isError"].is_null());

    // 8. pause -> action blocked -> resume -> emergency_stop -> action blocked
    rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "pause", "arguments": {"agent_id": "mcp-agent"}}}),
    );
    let paused_mv = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": {"name": "move", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "x": 50, "y": 50}}}),
    );
    assert_eq!(paused_mv["result"]["isError"], true);

    rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 16, "method": "tools/call", "params": {"name": "resume", "arguments": {"agent_id": "mcp-agent"}}}),
    );
    let stop = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 17, "method": "tools/call", "params": {"name": "emergency_stop", "arguments": {"reason": "mcp e2e test"}}}),
    );
    assert_eq!(parse_tool_json(&stop)["emergency_stopped"], true);

    let blocked_after_stop = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 18, "method": "tools/call", "params": {"name": "move", "arguments": {"agent_id": "mcp-agent", "cursor_id": cursor_id, "window_id": wid_str, "x": 50, "y": 50}}}),
    );
    assert_eq!(blocked_after_stop["result"]["isError"], true);

    // 9. get_state, release_window, destroy_cursor
    let state = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 19, "method": "tools/call", "params": {"name": "get_state", "arguments": {}}}),
    );
    assert_eq!(parse_tool_json(&state)["state"]["emergency_stopped"], true);

    rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 20, "method": "tools/call", "params": {"name": "release_window", "arguments": {"agent_id": "mcp-agent", "window_id": wid_str}}}),
    );
    rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 21, "method": "tools/call", "params": {"name": "destroy_cursor", "arguments": {"cursor_id": cursor_id}}}),
    );
}

#[test]
fn mcp_stdio_disconnect_cleans_up_locks_and_cursors() {
    let _serial = serialize_mcp_e2e_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse MCP Disconnect", 200, 180, 400, 300).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    // Simulate an MCP client creating a cursor, acquiring window + resource, then crashing (EOF)!
    let script = format!(
        "{}\n{}\n{}\n{}\n",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "create_cursor", "arguments": {"agent_id": "crash-agent"}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "acquire_window", "arguments": {"agent_id": "crash-agent", "window_id": wid_str}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "acquire_resource", "arguments": {"agent_id": "crash-agent", "resource_kind": "app_session", "app_name": "test.exe"}}}),
    );
    let mut out = Vec::new();
    serve_stdio(&runtime, BufReader::new(Cursor::new(script)), &mut out).unwrap();

    // After EOF disconnect, ALL locks, owned windows, and cursors for crash-agent MUST be released!
    let st = runtime.get_state();
    assert!(st.cursors.is_empty(), "orphaned cursor must be destroyed on disconnect");
    assert!(st.window_owners.is_empty(), "window ownership must be released on disconnect");
    assert!(st.locks.is_empty(), "all resource locks must be released on disconnect");
}

#[test]
fn loopback_http_requires_bearer_token_and_binds_localhost() {
    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    }));
    assert!(spawn_loopback_http(Arc::clone(&runtime), 0, "".into()).is_err());

    let addr = spawn_loopback_http(Arc::clone(&runtime), 0, "secret-token-xyz".into()).unwrap();
    assert!(addr.ip().is_loopback());

    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();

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

#[test]
fn mcp_phase3_assign_progress_handoff_and_kernel_status() {
    let _serial = serialize_mcp_e2e_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse MCP P3 Handoff", 190, 170, 420, 320).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    let expected_mode = if crunch_mouse_win32::discover_kernel_binary(None).is_some() {
        "lean4"
    } else {
        "rust_mirror"
    };

    // 1. get_kernel_status confirms active formal kernel mode and all 7 proven theorems.
    let ks = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "get_kernel_status", "arguments": {}}}),
    );
    let ks_body = parse_tool_json(&ks);
    assert_eq!(ks_body["kernel_mode"], expected_mode);
    assert_eq!(ks_body["proven_theorems"].as_array().unwrap().len(), 7);

    // 2. assign_window to gm-agent-a with character branding.
    let assigned = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "assign_window",
                "arguments": {
                    "agent_id": "gm-agent-a",
                    "window_id": wid_str,
                    "task_id": "gm-task-1",
                    "character_id": "char-1",
                    "character_name": "Riku",
                    "color": "#FF5252",
                    "auto_create_cursor": true
                }
            }
        }),
    );
    let assigned_body = parse_tool_json(&assigned);
    assert_eq!(assigned_body["assigned"], true);
    assert_eq!(assigned_body["kernel_mode"], expected_mode);
    let cur_a = assigned_body["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. update_task_progress
    let prog = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "update_task_progress",
                "arguments": {
                    "agent_id": "gm-agent-a",
                    "cursor_id": cur_a,
                    "progress": 60,
                    "activity_label": "Filling form"
                }
            }
        }),
    );
    assert_eq!(parse_tool_json(&prog)["cursor"]["task_progress"], 60);

    // 4. handoff_window atomically from gm-agent-a -> gm-agent-b
    let handoff = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "handoff_window",
                "arguments": {
                    "from_agent_id": "gm-agent-a",
                    "to_agent_id": "gm-agent-b",
                    "window_id": wid_str,
                    "to_task_id": "gm-task-2",
                    "character_name": "Sora",
                    "note": "Verify output"
                }
            }
        }),
    );
    let handoff_body = parse_tool_json(&handoff);
    assert_eq!(handoff_body["handed_off"], true);
    let cur_b = handoff_body["handoff"]["to_cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    // gm-agent-a MUST be rejected immediately after handoff.
    let old_click = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "click",
                "arguments": {
                    "agent_id": "gm-agent-a", "cursor_id": cur_a, "window_id": wid_str,
                    "x": 100, "y": 200
                }
            }
        }),
    );
    assert_eq!(old_click["result"]["isError"], true);

    // gm-agent-b MUST succeed immediately after handoff!
    let new_click = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "click",
                "arguments": {
                    "agent_id": "gm-agent-b", "cursor_id": cur_b, "window_id": wid_str,
                    "x": 100, "y": 200
                }
            }
        }),
    );
    assert!(new_click["result"]["isError"].is_null());

    // 5. unassign_window revokes ownership cleanly.
    let unassign = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "unassign_window", "arguments": {"agent_id": "gm-agent-b", "window_id": wid_str}}
        }),
    );
    assert_eq!(parse_tool_json(&unassign)["unassigned"], true);
}

#[test]
fn mcp_phase4_vlm_screenshot_adapters_cdp_and_replay() {
    let _serial = serialize_mcp_e2e_test();
    let scratch_log = std::env::var("CRUNCH_SCRATCH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("mcp_phase4_replay.jsonl");
    let _ = std::fs::remove_file(&scratch_log);

    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        audit_log_path: Some(scratch_log.clone()),
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse MCP Phase 4", 190, 170, 440, 340).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    // 1. Register loopback CDP endpoint (and reject non-loopback).
    let bad_cdp = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "register_cdp_endpoint", "arguments": {"endpoint_id": "bad", "host": "8.8.8.8", "port": 9222}}
        }),
    );
    assert_eq!(bad_cdp["result"]["isError"], true);

    let ok_cdp = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "register_cdp_endpoint", "arguments": {"endpoint_id": "chrome-local", "host": "127.0.0.1", "port": 9222}}
        }),
    );
    assert_eq!(parse_tool_json(&ok_cdp)["registered"], true);

    // 2. Register Blender IPC adapter preset and verify via list_adapters.
    let ok_adapter = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "register_adapter", "arguments": {"preset": "blender_ipc", "port": 9455, "auth_token": "tok"}}
        }),
    );
    assert_eq!(parse_tool_json(&ok_adapter)["registered"], true);

    let listed = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "list_adapters", "arguments": {}}}),
    );
    let listed_body = parse_tool_json(&listed);
    assert_eq!(listed_body["adapters"].as_array().unwrap().len(), 1);
    assert_eq!(listed_body["cdp_endpoints"].as_array().unwrap().len(), 1);

    // 3. Assign window, capture VLM JPEG screenshot with downscale + diff overlay.
    let assigned = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "assign_window", "arguments": {"agent_id": "p4-mcp", "window_id": wid_str, "auto_create_cursor": true}}
        }),
    );
    let cur_id = parse_tool_json(&assigned)["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    let shot_jpg = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "screenshot",
                "arguments": {
                    "agent_id": "p4-mcp", "cursor_id": cur_id, "window_id": wid_str,
                    "target": "client", "format": "jpeg", "quality": 75, "max_width": 240
                }
            }
        }),
    );
    assert_eq!(shot_jpg["result"]["content"][1]["mimeType"], "image/jpeg");
    assert_eq!(parse_tool_json(&shot_jpg)["mime_type"], "image/jpeg");

    // 4. Perform one click + one redacted secret, then replay_audit_log in visual mode.
    let _ = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "click", "arguments": {"agent_id": "p4-mcp", "cursor_id": cur_id, "window_id": wid_str, "x": 100, "y": 200}}
        }),
    );
    let _ = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {"name": "type_text", "arguments": {"agent_id": "p4-mcp", "cursor_id": cur_id, "window_id": wid_str, "text": "SecretMcp", "sensitive": true}}
        }),
    );

    let replay = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "replay_audit_log", "arguments": {"path": scratch_log.display().to_string(), "mode": "visual", "speed_scale": 10.0}}
        }),
    );
    let replay_body = parse_tool_json(&replay);
    assert_eq!(replay_body["mode"], "visual");
    assert_eq!(replay_body["total_entries"], 2);
    assert_eq!(replay_body["replayed"], 1);
    assert_eq!(replay_body["skipped_redacted"], 1);

    let _ = std::fs::remove_file(&scratch_log);
}

#[test]
fn mcp_compact_list_windows_grid_screenshot_smooth_move_and_click_wait() {
    let _serial = serialize_mcp_e2e_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app = TestWin32App::spawn("crunch-mouse Compact Grid Slide", 180, 160, 440, 340)
        .expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    // 1. Default list_windows (verbose=false) returns compact fields only!
    let compact_resp = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_windows", "arguments": {}}}),
    );
    let compact_body = parse_tool_json(&compact_resp);
    assert_eq!(compact_body["verbose"], false);
    let compact_win = compact_body["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["canonical_id"] == wid_str)
        .expect("target window listed in compact output");
    assert!(compact_win.get("canonical_id").is_some());
    assert!(compact_win.get("app_name").is_some());
    assert!(compact_win.get("title").is_some());
    assert!(compact_win.get("client_rect").is_some());
    assert!(compact_win.get("minimized").is_some());
    assert!(compact_win.get("is_elevated").is_some());
    assert!(compact_win.get("owner_agent").is_some());
    assert!(compact_win.get("hwnd").is_none(), "compact output must omit hwnd");
    assert!(compact_win.get("pid").is_none(), "compact output must omit pid");
    assert!(compact_win.get("window_rect").is_none(), "compact output must omit window_rect");
    assert!(
        compact_win.get("available_backends").is_none(),
        "compact output must omit available_backends"
    );

    // 2. list_windows(verbose=true) returns full WindowInfo fields!
    let verbose_resp = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_windows", "arguments": {"verbose": true}}}),
    );
    let verbose_body = parse_tool_json(&verbose_resp);
    assert_eq!(verbose_body["verbose"], true);
    let verbose_win = verbose_body["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["canonical_id"] == wid_str)
        .expect("target window listed in verbose output");
    assert!(verbose_win.get("hwnd").is_some());
    assert!(verbose_win.get("pid").is_some());
    assert!(verbose_win.get("window_rect").is_some());
    assert!(verbose_win.get("available_backends").is_some());

    // 3. Assign window, take screenshot with grid=true & grid_step=100.
    let assigned = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "assign_window", "arguments": {"agent_id": "grid-agent", "window_id": wid_str, "auto_create_cursor": true}}
        }),
    );
    let cur_id = parse_tool_json(&assigned)["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    let shot_plain = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "screenshot", "arguments": {"agent_id": "grid-agent", "cursor_id": cur_id, "window_id": wid_str, "target": "client", "grid": false}}
        }),
    );
    let shot_grid = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "screenshot", "arguments": {"agent_id": "grid-agent", "cursor_id": cur_id, "window_id": wid_str, "target": "client", "grid": true, "grid_step": 100}}
        }),
    );
    let plain_b64 = shot_plain["result"]["content"][1]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("shot_plain missing image data: {shot_plain}"));
    let grid_b64 = shot_grid["result"]["content"][1]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("shot_grid missing image data: {shot_grid}"));
    assert_ne!(
        plain_b64, grid_b64,
        "grid=true screenshot must annotate the image buffer with coordinate lines/labels"
    );

    // 4. Smooth move (duration_ms=40) and click (duration_ms=40, wait_after_ms=40) returning post_title & title_changed.
    let mv = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {"name": "move", "arguments": {"agent_id": "grid-agent", "cursor_id": cur_id, "window_id": wid_str, "x": 80, "y": 120, "duration_ms": 40}}
        }),
    );
    assert!(mv["result"]["isError"].is_null());

    let clk = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "click", "arguments": {"agent_id": "grid-agent", "cursor_id": cur_id, "window_id": wid_str, "x": 120, "y": 210, "duration_ms": 40, "wait_after_ms": 40}}
        }),
    );
    assert!(clk["result"]["isError"].is_null());
    let clk_body = parse_tool_json(&clk);
    assert_eq!(clk_body["post_title"], "crunch-mouse Compact Grid Slide");
    assert_eq!(clk_body["title_changed"], false);
}

#[test]
fn mcp_get_ui_tree_compact_default_and_full_tree_mode() {
    let _serial = serialize_mcp_e2e_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app =
        TestWin32App::spawn("crunch-mouse Compact UI Tree", 190, 170, 440, 340).expect("spawn app");
    let wid_str = app.window_id().unwrap().canonical();

    let assigned = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "assign_window", "arguments": {"agent_id": "uia-agent", "window_id": wid_str, "auto_create_cursor": true}}
        }),
    );
    let cur_id = parse_tool_json(&assigned)["cursor"]["cursor_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Default get_ui_tree (compact=true) returns flat compact elements without nested root.
    let compact_resp = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "get_ui_tree", "arguments": {"agent_id": "uia-agent", "cursor_id": cur_id, "window_id": wid_str}}
        }),
    );
    let compact_text = compact_resp["result"]["content"][0]["text"].as_str().unwrap();
    let compact_body: Value = serde_json::from_str(compact_text).unwrap();
    assert_eq!(compact_body["untrusted_external_data"], true);
    assert_eq!(compact_body["compact"], true);
    assert!(compact_body.get("root").is_none(), "compact mode must omit nested root tree");
    let total_nodes = compact_body["total_nodes"].as_u64().unwrap();
    let shown_nodes = compact_body["shown_nodes"].as_u64().unwrap();
    let elems = compact_body["elements"].as_array().unwrap();
    assert!(total_nodes >= shown_nodes && shown_nodes == elems.len() as u64);
    let btn = elems
        .iter()
        .find(|e| e.get("name").and_then(Value::as_str) == Some("Invoke Target"))
        .expect("Invoke Target button must appear in compact elements");
    assert_eq!(btn["control_type"], "Button");
    assert!(btn["patterns"].as_array().unwrap().iter().any(|p| p == "Invoke"));
    assert_eq!(btn["rect"].as_array().unwrap().len(), 4);
    assert!(btn.get("children").is_none());

    // 2. get_ui_tree(compact=false) returns full nested root tree for backward compatibility.
    let full_resp = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "get_ui_tree", "arguments": {"agent_id": "uia-agent", "cursor_id": cur_id, "window_id": wid_str, "compact": false}}
        }),
    );
    let full_text = full_resp["result"]["content"][0]["text"].as_str().unwrap();
    let full_body: Value = serde_json::from_str(full_text).unwrap();
    assert_eq!(full_body["untrusted_external_data"], true);
    assert!(full_body.get("root").is_some(), "compact=false must return full nested root tree");
    assert!(full_body.get("elements").is_none());
    assert!(
        compact_text.len() < full_text.len(),
        "compact JSON ({} bytes) should be smaller than full nested JSON ({} bytes)",
        compact_text.len(),
        full_text.len()
    );
}

#[test]
fn mcp_wait_until_text_appears_and_disappears_on_real_win32_window() {
    let _serial = serialize_mcp_e2e_test();
    let app =
        TestWin32App::spawn("crunch-mouse WaitUntil E2E", 160, 160, 420, 320).expect("spawn app");
    let runtime = Win32Runtime::new(RuntimeConfig {
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        disable_lean_kernel: true,
        ..Default::default()
    });
    let wid_str = app.window_id().expect("window_id").canonical();
    let assign = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "assign_window", "arguments": {"agent_id": "wait-e2e", "window_id": wid_str}}
        }),
    );
    assert_ne!(assign["result"]["isError"], true);

    // 1. text_appears matches existing window/control text immediately.
    let appears = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "wait_until",
                "arguments": {
                    "agent_id": "wait-e2e",
                    "window_id": wid_str,
                    "condition": {"kind": "text_appears", "text": "WaitUntil E2E"},
                    "timeout_ms": 2000,
                    "poll_interval_ms": 100
                }
            }
        }),
    );
    assert_ne!(appears["result"]["isError"], true);
    let appears_body = parse_tool_json(&appears);
    assert_eq!(appears_body["status"], "met");
    assert_eq!(appears_body["untrusted_external_data"], true);
    assert!(appears_body.get("tree_id").is_none());
    assert!(appears_body.get("matched_element_id").is_none());
    assert!(appears_body.get("match_count").is_none());
    assert!(!appears["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("WaitUntil E2E"));

    // 2. text_disappears succeeds immediately on complete Win32 tree when text is absent.
    let disappears = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "wait_until",
                "arguments": {
                    "agent_id": "wait-e2e",
                    "window_id": wid_str,
                    "condition": {"kind": "text_disappears", "text": "NonExistentLabelXYZ"},
                    "timeout_ms": 2000,
                    "poll_interval_ms": 100
                }
            }
        }),
    );
    assert_ne!(disappears["result"]["isError"], true);
    let disappears_body = parse_tool_json(&disappears);
    assert_eq!(disappears_body["status"], "met");
}
