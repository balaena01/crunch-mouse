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
    assert_eq!(list_tools["result"]["tools"].as_array().unwrap().len(), 36);
    assert_eq!(
        list_tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["inputSchema"]["properties"]["operation_id"].is_object())
            .count(),
        8
    );

    // 2. get_capabilities surfaces platform summary + cross-platform backends.
    let caps = rpc_call(
        &runtime,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get_capabilities", "arguments": {}}}),
    );
    let caps_body = parse_tool_json(&caps);
    assert_eq!(caps_body["mode"], "STRICT_ISOLATED");
    assert_eq!(caps_body["platform"]["platform_name"], "linux");
    assert_eq!(
        caps_body["platform"]["supports_native_strict_isolated"],
        false
    );
    assert_eq!(
        caps_body["environment"]["architecture"],
        std::env::consts::ARCH
    );
    assert_eq!(caps_body["environment"]["hotkey_registered"], false);
    assert_eq!(caps_body["environment"]["shared_pointer_injection"], false);
    assert!(caps_body["environment"]["native_capture"].is_null());
    assert!(!caps_body["environment"].to_string().contains("Stub Window"));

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
                "arguments": { "endpoint_id": "linux-chrome", "port": 9222, "matched_apps": ["unused-mock-only"] }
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

    let cid = runtime.get_state().cursors[0].cursor_id.clone();
    let args = json!({ "agent_id": "cross-agent", "cursor_id":cid, "window_id":wid.canonical(),
        "operation_id":"once-1", "x": 15, "y": 12 });
    let click = |args: &Value| crunch_mouse_mcp::call_tool(&runtime, "click", args);
    let mut malformed = args.clone();
    malformed["snapshot_id"] = json!(42);
    assert_eq!(click(&malformed)["isError"], true);
    let before = runtime.get_audit_log(None, 100).len();
    assert_eq!(click(&args)["isError"], true);
    assert_eq!(runtime.get_audit_log(None, 100).len(), before + 1);
    assert!(click(&args)["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("duplicate_operation"));
    assert_eq!(runtime.get_audit_log(None, 100).len(), before + 1);
    let invalid_port = json!({"endpoint_id":"fixture","port":65537,"matched_apps":["fixture"]});
    assert_eq!(
        crunch_mouse_mcp::call_tool(&runtime, "register_cdp_endpoint", &invalid_port)["isError"],
        true
    );
    for bad in [
        json!({"endpoint_id":"bad","port":12345,"matched_apps":[1]}),
        json!({"endpoint_id":"bad","port":12345,"title_filter":false}),
    ] {
        assert_eq!(
            crunch_mouse_mcp::call_tool(&runtime, "register_cdp_endpoint", &bad)["isError"],
            true
        );
    }
    assert_eq!(runtime.list_cdp_endpoints().len(), 1);
    let invalid_image = json!({"agent_id":"cross-agent","window_id":wid.canonical(),
        "target":"sub_rect", "rect":{"left":0,"top":0,"right":4294967297_u64,"bottom":2}});
    assert_eq!(
        crunch_mouse_mcp::call_tool(&runtime, "screenshot", &invalid_image)["isError"],
        true
    );

    // Simulate a bridge that executed a command and then lost the receipt.
    use crunch_mouse_core::{
        AdapterInfo, AllowedOp, AppAdapter, CoreError, ExecutionOutcome, InputAction,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    struct MissingReply(AtomicUsize);
    impl AppAdapter for MissingReply {
        fn info(&self) -> AdapterInfo {
            AdapterInfo {
                adapter_id: "fixture".into(),
                name: "fixture".into(),
                matched_apps: vec!["chromium".into()],
                endpoint: None,
                non_interfering: true,
                supported_ops: vec![AllowedOp::Click],
                semantic_actions: vec![],
            }
        }
        fn execute(&self, _: &WindowInfo, _: &InputAction) -> Result<ExecutionOutcome, CoreError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(CoreError::IoError {
                    reason: "fixture".into(),
                });
            }
            Ok(ExecutionOutcome {
                backend: crunch_mouse_core::BackendKind::AppAdapter,
                dispatched: false,
                side_effects: crunch_mouse_core::SideEffectReport {
                    may_have_executed: true,
                    ..Default::default()
                },
                verification: crunch_mouse_core::VerificationStatus::Unverified {
                    reason: "fixture".into(),
                },
                latency_ms: 0.0,
                diff: None,
            })
        }
    }
    let bridge = Arc::new(MissingReply(AtomicUsize::new(0)));
    runtime.register_adapter(bridge.clone());
    let mut repeated = args.clone();
    repeated["operation_id"] = json!("once-2");
    for status in ["uncertain", "duplicate_suppressed"] {
        let reply = click(&repeated);
        assert_eq!(reply["isError"], true);
        let detail: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(detail["delivery"], status);
        assert_eq!(detail["retry_automatically"], false);
        if status == "uncertain" {
            assert_eq!(detail["may_have_executed"], true);
        }
    }
    assert_eq!(bridge.0.load(Ordering::SeqCst), 1);
    // A negative acknowledgement with possible effects is also unsafe to retry.
    repeated["operation_id"] = json!("once-3");
    let reply = click(&repeated);
    assert_eq!(reply["isError"], true);
    let detail: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(detail["delivery"], "uncertain");
    assert_eq!(detail["retry_automatically"], false);
    assert_eq!(bridge.0.load(Ordering::SeqCst), 2);
    assert!(runtime
        .get_audit_log(None, 100)
        .iter()
        .all(|e| e.action_payload.is_none()));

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

#[test]
fn mcp_cross_platform_image_delivery_keeps_full_coordinates_and_scopes_bases() {
    use crunch_mouse_core::{CaptureResult, CaptureTarget, CoreError, UiTreeSnapshot};
    use crunch_mouse_runtime::{
        CaptureOptions, FrameCache, FrameRequest, PlatformBackend, PlatformCapabilities, RgbaImage,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Synthetic {
        window: WindowInfo,
        cache: FrameCache,
        changed: AtomicBool,
    }

    impl PlatformBackend for Synthetic {
        fn platform_name(&self) -> &'static str {
            "fixture"
        }
        fn platform_capabilities(&self) -> PlatformCapabilities {
            StubPlatformBackend::new("fixture").platform_capabilities()
        }
        fn list_windows(
            &self,
            _: bool,
            _: &HashSet<u64>,
            _: &dyn Fn(WindowId) -> Option<String>,
        ) -> Vec<WindowInfo> {
            vec![self.window.clone()]
        }
        fn resolve_window(
            &self,
            id: WindowId,
            _: &dyn Fn(WindowId) -> Option<String>,
        ) -> Option<WindowInfo> {
            (id == self.window.window_id).then(|| self.window.clone())
        }
        fn get_ui_tree(
            &self,
            _: &WindowInfo,
            _: usize,
            _: usize,
        ) -> Result<UiTreeSnapshot, CoreError> {
            panic!("No tree expected")
        }
        fn capture(
            &self,
            _: Option<&WindowInfo>,
            _: &CaptureTarget,
            _: &CaptureOptions,
        ) -> CaptureResult {
            panic!("Use the delivery-aware path")
        }
        fn capture_for_delivery(
            &self,
            window: Option<&WindowInfo>,
            target: &CaptureTarget,
            options: &CaptureOptions,
            request: &FrameRequest,
        ) -> CaptureResult {
            assert_eq!(target, &CaptureTarget::Client);
            let w = window.unwrap();
            let mut data = Vec::with_capacity(320 * 180 * 4);
            for y in 0..180 {
                for x in 0..320 {
                    data.extend_from_slice(&[
                        (x / 8) as u8,
                        (y / 4) as u8,
                        ((x + y) / 16) as u8,
                        255,
                    ]);
                }
            }
            if self.changed.load(Ordering::SeqCst) {
                data[4 * (10 * 320 + 20)] ^= 1;
            }
            self.cache.render(
                request,
                RgbaImage {
                    width: 320,
                    height: 180,
                    data,
                },
                "fixture".into(),
                w.window_id,
                w.window_rect,
                w.client_rect,
                w.client_rect,
                w.dpi,
                options,
            )
        }
    }

    let id = WindowId::new(42, 432, 11);
    let backend = Synthetic {
        window: WindowInfo {
            window_id: id,
            canonical_id: id.canonical(),
            hwnd: id.native_id(),
            pid: id.pid,
            process_start_time_100ns: id.process_start_time_100ns,
            app_name: "fixture".into(),
            title: "Fixture".into(),
            class_name: "Mock".into(),
            window_rect: RectI32::new(0, 0, 320, 180),
            client_rect: RectI32::new(0, 0, 320, 180),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![],
            is_elevated: Some(false),
        },
        cache: FrameCache::default(),
        changed: AtomicBool::new(false),
    };
    let rt = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            enable_overlay: false,
            enable_hotkey: false,
            enable_human_monitor: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );
    let request = |agent: &str, include: bool, base: Option<&Value>| {
        let mut args = json!({"agent_id":agent, "window_id":id.canonical(), "target":"client",
            "include_diff":false, "include_image":include, "allow_patch":true});
        if let Some(base) = base {
            args["since_snapshot_id"] = base["meta"]["snapshot_id"].clone();
        }
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"screenshot","arguments":args}});
        let response = handle_jsonrpc_message(&rt, &msg).unwrap();
        let meta = parse_tool_json(&response);
        let items = response["result"]["content"].as_array().unwrap();
        let b64_len = items
            .get(1)
            .and_then(|v| v["data"].as_str())
            .map_or(0, str::len);
        assert_eq!(meta["base64_bytes_len"], b64_len);
        assert_eq!(items.len(), if b64_len > 0 { 2 } else { 1 });
        let len = serde_json::to_vec(&response).unwrap().len();
        (meta, len)
    };
    let (full, full_len) = request("a", true, None);
    assert_eq!(full["transfer"]["kind"], "full");
    let (info, meta_len) = request("a", false, None);
    assert_eq!(info["transfer"]["kind"], "metadata_only");
    let (same, same_len) = request("a", true, Some(&full));
    assert_eq!(same["transfer"]["kind"], "unchanged");
    assert_eq!(same["base64_bytes_len"], 0);
    rt.backend().changed.store(true, Ordering::SeqCst);
    let (patch, patch_len) = request("a", true, Some(&same));
    assert_eq!(patch["transfer"]["kind"], "patch");
    assert_eq!(
        patch["transfer"]["base_snapshot_id"],
        same["meta"]["snapshot_id"]
    );
    assert_eq!(
        patch["transfer"]["rect"],
        json!({"left":20,"top":10,"right":21,"bottom":11})
    );
    assert_eq!(
        patch["meta"]["image_size"],
        json!({"width":320, "height":180})
    );
    assert!(same_len < full_len && meta_len < full_len && patch_len < full_len);
    let (foreign, _) = request("b", true, Some(&patch));
    assert_eq!(foreign["transfer"]["kind"], "full");
    println!("MCP serialized JSON bytes: full={full_len} metadata={meta_len} unchanged={same_len} patch={patch_len}");
}

#[test]
fn mcp_screenshot_reports_redaction_and_withholds_image_when_fail_closed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crunch_mouse_core::{CaptureResult, CaptureTarget, CoreError, UiTreeSnapshot};
    use crunch_mouse_runtime::{
        CaptureOptions, FrameCache, FrameRequest, PlatformBackend, PlatformCapabilities, RgbaImage,
        SecureFieldScan,
    };

    struct SecureFixture {
        window: WindowInfo,
        cache: FrameCache,
        fail_scan: AtomicBool,
    }

    impl PlatformBackend for SecureFixture {
        fn platform_name(&self) -> &'static str {
            "fixture"
        }
        fn platform_capabilities(&self) -> PlatformCapabilities {
            StubPlatformBackend::new("fixture").platform_capabilities()
        }
        fn list_windows(
            &self,
            _: bool,
            _: &std::collections::HashSet<u64>,
            _: &dyn Fn(WindowId) -> Option<String>,
        ) -> Vec<WindowInfo> {
            vec![self.window.clone()]
        }
        fn resolve_window(
            &self,
            id: WindowId,
            _: &dyn Fn(WindowId) -> Option<String>,
        ) -> Option<WindowInfo> {
            (id == self.window.window_id).then(|| self.window.clone())
        }
        fn get_ui_tree(&self, _: &WindowInfo, _: usize, _: usize) -> Result<UiTreeSnapshot, CoreError> {
            Err(CoreError::TargetMismatch)
        }
        fn supports_secure_field_scan(&self) -> bool {
            true
        }
        fn secure_field_regions(&self, _: &WindowInfo, _: Duration) -> SecureFieldScan {
            if self.fail_scan.load(Ordering::SeqCst) {
                SecureFieldScan::failed("detector unavailable")
            } else {
                SecureFieldScan::Complete {
                    source: "fixture_password",
                    regions: vec![RectI32::new(40, 20, 120, 44)],
                }
            }
        }
        fn capture(&self, w: Option<&WindowInfo>, t: &CaptureTarget, o: &CaptureOptions) -> CaptureResult {
            self.capture_for_delivery(w, t, o, &FrameRequest::full(t))
        }
        fn capture_for_delivery(
            &self,
            w: Option<&WindowInfo>,
            _: &CaptureTarget,
            options: &CaptureOptions,
            request: &FrameRequest,
        ) -> CaptureResult {
            let w = w.unwrap();
            let img = RgbaImage {
                width: 200,
                height: 100,
                data: vec![240; 200 * 100 * 4],
            };
            self.cache.render(
                request,
                img,
                "fixture".into(),
                w.window_id,
                w.window_rect,
                w.client_rect,
                w.client_rect,
                w.dpi,
                options,
            )
        }
    }

    let id = WindowId::new(77, 900, 12);
    let backend = SecureFixture {
        window: WindowInfo {
            window_id: id,
            canonical_id: id.canonical(),
            hwnd: id.native_id(),
            pid: id.pid,
            process_start_time_100ns: id.process_start_time_100ns,
            app_name: "fixture".into(),
            title: "Login".into(),
            class_name: "Mock".into(),
            window_rect: RectI32::new(0, 0, 200, 100),
            client_rect: RectI32::new(0, 0, 200, 100),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![],
            is_elevated: Some(false),
        },
        cache: FrameCache::default(),
        fail_scan: AtomicBool::new(false),
    };
    let rt = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            enable_overlay: false,
            enable_hotkey: false,
            enable_human_monitor: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );

    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "screenshot",
            "arguments": {
                "agent_id": "a",
                "window_id": id.canonical(),
                "target": "client"
            }
        }
    });
    let masked = handle_jsonrpc_message(&rt, &msg).unwrap();
    let meta = parse_tool_json(&masked);
    assert_eq!(meta["redaction"]["source"], "fixture_password");
    assert_eq!(meta["redaction"]["masked_regions"], 1);
    assert_eq!(masked["result"]["content"].as_array().unwrap().len(), 2);

    rt.backend().fail_scan.store(true, Ordering::SeqCst);
    let withheld = handle_jsonrpc_message(&rt, &msg).unwrap();
    let withheld_meta = parse_tool_json(&withheld);
    assert_eq!(withheld["result"]["content"].as_array().unwrap().len(), 1);
    assert!(withheld_meta["redaction"].is_null());
    assert_eq!(withheld_meta["status"]["status"], "unavailable");
    assert!(withheld_meta["status"]["reason"]
        .as_str()
        .unwrap()
        .contains("detector unavailable"));
}
