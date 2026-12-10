use std::io::{BufReader, Cursor};

use crunch_mouse_core::{BackendKind, OperationMode, RectI32, WindowId, WindowInfo};
use crunch_mouse_mcp::{handle_jsonrpc_message, serve_stdio};
use crunch_mouse_runtime::{MouseRuntime, RuntimeConfig, StubPlatformBackend};
use serde_json::{json, Value};

fn rpc_call(runtime: &MouseRuntime<StubPlatformBackend>, req: Value) -> Value {
    handle_jsonrpc_message(runtime, &req).expect("JSON-RPC response")
}

fn parse_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text content");
    serde_json::from_str(text).expect("tool JSON text")
}

#[test]
fn mcp_cross_platform_stub_backend_lifecycle_and_capabilities() {
    let backend = StubPlatformBackend::new("linux");
    let wid = WindowId::from_native(0x2a00_0001, 4321, 999_000);
    backend.register_window(WindowInfo {
        window_id: wid,
        canonical_id: wid.canonical(),
        hwnd: wid.native_id(),
        pid: wid.pid,
        process_start_time_100ns: wid.process_start_time_100ns,
        app_name: "chromium".into(),
        title: "Cross-Platform Stub Window".into(),
        class_name: "Chromium".into(),
        window_rect: RectI32::new(0, 0, 1280, 720),
        client_rect: RectI32::new(0, 0, 1280, 720),
        dpi: 96,
        visible: true,
        minimized: false,
        owner_agent: None,
        available_backends: vec![BackendKind::Cdp, BackendKind::AppAdapter],
        is_elevated: Some(false),
    });

    let runtime = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            mode: OperationMode::StrictIsolated,
            enable_overlay: false,
            enable_hotkey: false,
            enable_human_monitor: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );

    // 1. initialize & tools/list work identically without Win32.
    let init = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "crunch-mouse");

    let list_tools = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    assert_eq!(list_tools["result"]["tools"].as_array().unwrap().len(), 35);

    // 2. get_capabilities surfaces platform summary + cross-platform backends.
    let caps = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get_capabilities", "arguments": {}}}),
    );
    let caps_body = parse_tool_json(&caps);
    assert_eq!(caps_body["mode"], "STRICT_ISOLATED");
    assert_eq!(caps_body["platform"]["platform_name"], "linux");
    assert_eq!(caps_body["platform"]["supports_native_strict_isolated"], false);

    // 3. list_windows & register_cdp_endpoint / register_adapter work OS-independently.
    let list_w = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "list_windows", "arguments": {}}}),
    );
    let list_body = parse_tool_json(&list_w);
    assert_eq!(list_body["count"], 1);
    assert_eq!(list_body["windows"][0]["app_name"], "chromium");

    let cdp_reg = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "register_cdp_endpoint",
                "arguments": { "endpoint_id": "linux-chrome", "port": 9222 }
            }
        }),
    );
    assert_ne!(cdp_reg["result"]["isError"], true);

    let adapter_reg = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "register_adapter",
                "arguments": { "preset": "blender_ipc", "port": 18080 }
            }
        }),
    );
    assert_ne!(adapter_reg["result"]["isError"], true);

    let adapters = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "list_adapters", "arguments": {}}}),
    );
    let adapters_body = parse_tool_json(&adapters);
    assert_eq!(adapters_body["cdp_endpoints"].as_array().unwrap().len(), 1);
    assert_eq!(adapters_body["adapters"].as_array().unwrap().len(), 1);

    // 4. Native screenshot/UI tree fail cleanly on stub backend without crashing.
    let assign = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {
                "name": "assign_window",
                "arguments": { "agent_id": "cross-agent", "window_id": wid.canonical() }
            }
        }),
    );
    assert_ne!(assign["result"]["isError"], true);

    let ui_tree = rpc_call(
        &runtime,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {
                "name": "get_ui_tree",
                "arguments": { "agent_id": "cross-agent", "window_id": wid.canonical() }
            }
        }),
    );
    assert_eq!(ui_tree["result"]["isError"], true);

    // 5. stdio disconnect cleans up agent resources cleanly.
    let input = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "create_cursor",
                "arguments": { "agent_id": "ephemeral-linux-agent" }
            }
        })
    );
    let mut out = Vec::new();
    serve_stdio(&runtime, BufReader::new(Cursor::new(input)), &mut out).unwrap();
    let state = runtime.get_state();
    assert!(
        state
            .cursors
            .iter()
            .all(|c| c.agent_id != "ephemeral-linux-agent"),
        "disconnecting stdio client must release its cursors"
    );
}
