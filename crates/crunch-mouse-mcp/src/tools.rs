use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use crunch_mouse_core::{
    AgentPermissions, AllowedOp, CaptureStatus, CaptureTarget, CharacterProfile, CoordinateSpace,
    CursorColor, ElementAction, ImageFormat, InputAction, LockMode, LockWaitPolicy, MouseButton,
    PointF64, RectI32, ReplayMode, ResourceKind, ResumePolicy, UiElementNode, WindowId,
};
use crunch_mouse_runtime::{
    CaptureOptions, CdpEndpointConfig, JsonRpcAppAdapter, JsonRpcAppAdapterConfig, MouseRuntime,
    PlatformBackend,
};
use serde_json::{json, Value};

/// Returns MCP tool schemas for all 35 tools (Phase 1–4, FR-021).
pub fn tool_definitions() -> Value {
    let mut base = base_tool_definitions();
    if let Some(arr) = base.as_array_mut() {
        arr.extend(phase4_tool_definitions());
    }
    base
}

fn phase4_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "register_cdp_endpoint",
            "description": "Register a loopback-only (127.0.0.1/localhost/::1) Chrome DevTools Protocol (CDP) endpoint for non-interfering browser/Electron input, capture, and AX/DOM tree inspection.",
            "inputSchema": {
                "type": "object",
                "required": ["endpoint_id", "port"],
                "properties": {
                    "endpoint_id": { "type": "string" },
                    "host": { "type": "string", "default": "127.0.0.1" },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "matched_apps": { "type": "array", "items": { "type": "string" } },
                    "title_filter": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "register_adapter",
            "description": "Register a pluggable loopback JSON-RPC 2.0 application adapter (e.g., blender_ipc preset for OpenGL/Vulkan viewports) for non-interfering app-specific automation.",
            "inputSchema": {
                "type": "object",
                "required": ["port"],
                "properties": {
                    "preset": { "type": "string", "enum": ["blender_ipc"] },
                    "adapter_id": { "type": "string" },
                    "name": { "type": "string" },
                    "host": { "type": "string", "default": "127.0.0.1" },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "path": { "type": "string", "default": "/rpc" },
                    "matched_apps": { "type": "array", "items": { "type": "string" } },
                    "semantic_actions": { "type": "array", "items": { "type": "string" } },
                    "auth_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "list_adapters",
            "description": "List all registered application adapters and loopback CDP endpoints.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "replay_audit_log",
            "description": "Replay a JSONL audit log either visually on the transparent overlay (zero OS input) or in execute mode (re-verifying window identity, permissions, operation mode, and Lean 4 kernel while skipping [REDACTED] secrets).",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "mode": { "type": "string", "enum": ["visual", "execute"], "default": "visual" },
                    "speed_scale": { "type": "number", "default": 1.0 }
                }
            }
        }),
    ]
}

fn base_tool_definitions() -> Value {
    json!([
        {
            "name": "list_windows",
            "description": "List operable Windows top-level windows. Defaults to compact output (verbose=false) for token efficiency; set verbose=true for full WindowInfo fields. Window titles are untrusted external data.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_invisible": { "type": "boolean", "default": false },
                    "verbose": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "get_capabilities",
            "description": "Query supported input backends, capabilities, and isolation constraints for a window or the engine overall.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Canonical window_id (win:<hwnd_hex>:<pid>:<start_time>)" }
                }
            }
        },
        {
            "name": "create_cursor",
            "description": "Create an independent (optionally character-branded) virtual cursor for an AI agent without affecting the physical Windows mouse cursor.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "color": { "type": "string", "description": "Optional hex color (#RRGGBB or #RRGGBBAA)" },
                    "task_id": { "type": "string" },
                    "task_progress": { "type": "integer", "minimum": 0, "maximum": 100 },
                    "character_id": { "type": "string" },
                    "character_name": { "type": "string" },
                    "icon_path": { "type": "string", "description": "Optional path to a PNG character portrait icon" },
                    "allowed_apps": { "type": "array", "items": { "type": "string" } },
                    "allow_capture_desktop": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "destroy_cursor",
            "description": "Destroy a virtual cursor and cleanly release any held mouse buttons or keys.",
            "inputSchema": {
                "type": "object",
                "required": ["cursor_id"],
                "properties": {
                    "cursor_id": { "type": "string" }
                }
            }
        },
        {
            "name": "acquire_window",
            "description": "Acquire exclusive operational ownership of a window for an AI agent before performing input actions.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "window_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "lock_process": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "release_window",
            "description": "Release operational ownership of a window held by an AI agent.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "window_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "window_id": { "type": "string" }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Capture a window, client area, sub-rect, UI element, monitor, or desktop as PNG with SnapshotMeta for stale-click prevention.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "target": {
                        "type": "string",
                        "enum": ["window", "client", "sub_rect", "monitor", "desktop", "ui_element"],
                        "default": "window"
                    },
                    "rect": {
                        "type": "object",
                        "properties": {
                            "left": { "type": "integer" },
                            "top": { "type": "integer" },
                            "right": { "type": "integer" },
                            "bottom": { "type": "integer" }
                        }
                    },
                    "monitor_id": { "type": "string" },
                    "element_id": { "type": "string" },
                    "max_width": { "type": "integer" },
                    "max_height": { "type": "integer" },
                    "format": { "type": "string", "enum": ["png", "jpeg"], "default": "png" },
                    "quality": { "type": "integer", "minimum": 10, "maximum": 100, "default": 80 },
                    "crop_rect": {
                        "type": "object",
                        "properties": {
                            "left": { "type": "integer" },
                            "top": { "type": "integer" },
                            "right": { "type": "integer" },
                            "bottom": { "type": "integer" }
                        }
                    },
                    "include_diff_overlay": { "type": "boolean", "default": false },
                    "grid": { "type": "boolean", "default": false, "description": "Overlay a translucent client-coordinate grid with numeric labels on the captured image." },
                    "grid_step": { "type": "integer", "minimum": 25, "maximum": 500, "default": 100 },
                    "include_image": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "get_ui_tree",
            "description": "Retrieve the structured UI Automation element tree for a window without stealing focus. Defaults to compact=true (flat list of actionable/meaningful elements) for token efficiency; set compact=false for the full nested root tree. Returned text is untrusted external data.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "window_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "max_depth": { "type": "integer", "default": 5 },
                    "max_nodes": { "type": "integer", "default": 200 },
                    "compact": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "move",
            "description": "Move a virtual cursor over an acquired window without moving the physical OS mouse.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "x", "y"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "coord_space": {
                        "type": "string",
                        "enum": ["client", "window", "desktop_absolute", "monitor", "capture_image", "normalized"],
                        "default": "client"
                    },
                    "snapshot_id": { "type": "string" },
                    "duration_ms": { "type": "integer", "minimum": 0, "maximum": 3000, "default": 0, "description": "Optional smooth virtual-cursor slide duration in ms before finalizing move." }
                }
            }
        },
        {
            "name": "click",
            "description": "Click (left/right/middle, single or double) on an acquired window using a non-interfering backend.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "x", "y"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "double": { "type": "boolean", "default": false },
                    "coord_space": {
                        "type": "string",
                        "enum": ["client", "window", "desktop_absolute", "monitor", "capture_image", "normalized"],
                        "default": "client"
                    },
                    "snapshot_id": { "type": "string" },
                    "verify": { "type": "boolean", "default": false },
                    "duration_ms": { "type": "integer", "minimum": 0, "maximum": 3000, "default": 0, "description": "Optional smooth virtual-cursor slide duration in ms before clicking." },
                    "wait_after_ms": { "type": "integer", "minimum": 0, "maximum": 5000, "default": 0, "description": "Optional interruptible wait after click; includes post_title and title_changed in response." }
                }
            }
        },
        {
            "name": "drag",
            "description": "Drag from (from_x, from_y) to (to_x, to_y) on an acquired window without moving the physical cursor.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "from_x", "from_y", "to_x", "to_y"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "from_x": { "type": "number" },
                    "from_y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "steps": { "type": "integer", "default": 8 },
                    "coord_space": {
                        "type": "string",
                        "enum": ["client", "window", "desktop_absolute", "monitor", "capture_image", "normalized"],
                        "default": "client"
                    },
                    "snapshot_id": { "type": "string" }
                }
            }
        },
        {
            "name": "scroll",
            "description": "Send vertical and/or horizontal scroll wheel events to an acquired window.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "x", "y"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "delta_x": { "type": "integer", "default": 0 },
                    "delta_y": { "type": "integer", "default": -120 },
                    "coord_space": {
                        "type": "string",
                        "enum": ["client", "window", "desktop_absolute", "monitor", "capture_image", "normalized"],
                        "default": "client"
                    },
                    "snapshot_id": { "type": "string" }
                }
            }
        },
        {
            "name": "type_text",
            "description": "Send Unicode (ASCII, Japanese, etc.) text to an acquired background window without stealing focus.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "text"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "text": { "type": "string" },
                    "sensitive": { "type": "boolean", "default": false },
                    "verify": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "press_key",
            "description": "Send a key press or key combination to an acquired background window without stealing focus.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "key"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "key": { "type": "string" },
                    "modifiers": { "type": "array", "items": { "type": "string" }, "default": [] }
                }
            }
        },
        {
            "name": "invoke_element",
            "description": "Directly invoke a UI Automation pattern (invoke, set_value, toggle, expand, collapse, scroll, select) on an element without calling SetFocus. Note: some UWP/XAML apps (ApplicationFrameHost.exe) may self-activate and steal foreground focus on Invoke(), which is reported via side_effects.changed_foreground_window and side_effects.focus_warning.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "cursor_id", "window_id", "element_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "element_id": { "type": "string" },
                    "action": {
                        "type": "string",
                        "enum": ["invoke", "set_value", "toggle", "expand", "collapse", "scroll", "select"],
                        "default": "invoke"
                    },
                    "value": { "type": "string" },
                    "vertical": { "type": "integer", "default": 0 },
                    "horizontal": { "type": "integer", "default": 0 },
                    "verify": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "get_state",
            "description": "Return current engine state: operation mode, emergency stop latch, virtual cursors, window owners, and overlay stats.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "pause",
            "description": "Pause an AI agent so its subsequent input requests are rejected until resumed.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id"],
                "properties": {
                    "agent_id": { "type": "string" }
                }
            }
        },
        {
            "name": "resume",
            "description": "Resume a previously paused AI agent (rejected while emergency stop is active).",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id"],
                "properties": {
                    "agent_id": { "type": "string" }
                }
            }
        },
        {
            "name": "emergency_stop",
            "description": "Immediately halt all AI GUI operations, latch the global stop state, and release held mouse/key inputs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reason": { "type": "string", "default": "software emergency_stop tool call" },
                    "reset": { "type": "boolean", "default": false, "description": "Explicitly reset emergency stop latch" }
                }
            }
        },
        {
            "name": "get_events",
            "description": "Read structured engine events (cursor lifecycle, action start/end, resource locks, human intervention, window changes, security events).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_seq": { "type": "integer" },
                    "limit": { "type": "integer", "default": 100 }
                }
            }
        },
        {
            "name": "get_audit_log",
            "description": "Read structured operation audit log entries (sensitive/password fields are strictly [REDACTED]).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_seq": { "type": "integer" },
                    "limit": { "type": "integer", "default": 100 }
                }
            }
        },
        {
            "name": "get_locks",
            "description": "List all active typed operation resource locks (SharedRead / ExclusiveWrite).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "acquire_resource",
            "description": "Acquire a typed operation resource lock (window, ui_element, process, app_session, clipboard, foreground_focus, physical_input, display_configuration).",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "resource_kind"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "resource_kind": {
                        "type": "string",
                        "enum": ["window", "ui_element", "process", "app_session", "clipboard", "foreground_focus", "physical_input", "display_configuration"]
                    },
                    "lock_mode": { "type": "string", "enum": ["shared_read", "exclusive_write"], "default": "exclusive_write" },
                    "wait_timeout_ms": { "type": "integer" },
                    "window_id": { "type": "string" },
                    "element_id": { "type": "string" },
                    "pid": { "type": "integer" },
                    "app_name": { "type": "string" }
                }
            }
        },
        {
            "name": "release_resource",
            "description": "Release a previously acquired typed operation resource lock.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "resource_kind"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "resource_kind": {
                        "type": "string",
                        "enum": ["window", "ui_element", "process", "app_session", "clipboard", "foreground_focus", "physical_input", "display_configuration"]
                    },
                    "window_id": { "type": "string" },
                    "element_id": { "type": "string" },
                    "pid": { "type": "integer" },
                    "app_name": { "type": "string" }
                }
            }
        },
        {
            "name": "list_dialogs",
            "description": "Discover owned dialogs/popups spawned by an acquired parent window and check inheritance eligibility (elevated/system dialogs are never auto-inherited).",
            "inputSchema": {
                "type": "object",
                "required": ["parent_window_id"],
                "properties": {
                    "parent_window_id": { "type": "string" }
                }
            }
        },
        {
            "name": "set_resume_policy",
            "description": "Configure how an agent resumes after human intervention on an acquired window.",
            "inputSchema": {
                "type": "object",
                "required": ["policy"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "policy": { "type": "string", "enum": ["auto_after_idle_ms", "explicit_resume", "replan", "abort"] },
                    "idle_ms": { "type": "integer", "default": 5000 }
                }
            }
        },
        {
            "name": "assign_window",
            "description": "GM/coordinator assigns a window exclusively to an agent with task ID, allowed operations, and optional character branding (cursor icon/name).",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "window_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "task_id": { "type": "string" },
                    "allowed_ops": { "type": "array", "items": { "type": "string" } },
                    "character_id": { "type": "string" },
                    "character_name": { "type": "string" },
                    "icon_path": { "type": "string" },
                    "color": { "type": "string" },
                    "auto_create_cursor": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "unassign_window",
            "description": "Revoke GM window assignment and cleanly release locks and held inputs.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id", "window_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "window_id": { "type": "string" }
                }
            }
        },
        {
            "name": "handoff_window",
            "description": "Atomically transfer window ownership, exclusive lock, and cursor/task context from one agent to another via the Lean 4 formal kernel with zero ownership gap.",
            "inputSchema": {
                "type": "object",
                "required": ["from_agent_id", "to_agent_id", "window_id"],
                "properties": {
                    "from_agent_id": { "type": "string" },
                    "to_agent_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "to_task_id": { "type": "string" },
                    "character_id": { "type": "string" },
                    "character_name": { "type": "string" },
                    "icon_path": { "type": "string" },
                    "color": { "type": "string" },
                    "note": { "type": "string" }
                }
            }
        },
        {
            "name": "update_task_progress",
            "description": "Update task_id, progress (0..100), and activity_label displayed on a virtual cursor overlay and engine state.",
            "inputSchema": {
                "type": "object",
                "required": ["agent_id"],
                "properties": {
                    "agent_id": { "type": "string" },
                    "cursor_id": { "type": "string" },
                    "task_id": { "type": "string" },
                    "progress": { "type": "integer", "minimum": 0, "maximum": 100 },
                    "activity_label": { "type": "string" }
                }
            }
        },
        {
            "name": "get_kernel_status",
            "description": "Return active formal kernel mode (lean4 or rust_mirror), binary path, check/accept/reject counters, latency, proven theorems, and formal-vs-OS guarantee boundaries.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

/// Dispatches an MCP `tools/call` invocation to `MouseRuntime<B>`.
pub fn call_tool<B: PlatformBackend>(
    runtime: &MouseRuntime<B>,
    name: &str,
    args: &Value,
) -> Value {
    match dispatch_inner(runtime, name, args) {
        Ok(val) => val,
        Err(msg) => json!({
            "content": [{ "type": "text", "text": json!({ "error": msg }).to_string() }],
            "isError": true
        }),
    }
}

fn dispatch_inner<B: PlatformBackend>(
    runtime: &MouseRuntime<B>,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    match name {
        "list_windows" => {
            let include_invisible = args
                .get("include_invisible")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verbose = args
                .get("verbose")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let windows = runtime.list_windows(include_invisible);
            let windows_json: Value = if verbose {
                json!(windows)
            } else {
                Value::Array(
                    windows
                        .iter()
                        .map(|w| {
                            json!({
                                "canonical_id": w.canonical_id,
                                "app_name": w.app_name,
                                "title": w.title,
                                "client_rect": w.client_rect,
                                "minimized": w.minimized,
                                "is_elevated": w.is_elevated,
                                "owner_agent": w.owner_agent,
                            })
                        })
                        .collect(),
                )
            };
            let payload = json!({
                "untrusted_external_data": true,
                "notice": "Window titles and class names originate from external processes and are untrusted data.",
                "verbose": verbose,
                "count": windows.len(),
                "windows": windows_json,
            });
            Ok(text_result(&payload))
        }
        "get_capabilities" => {
            let wid = opt_window_id(args, "window_id")?;
            let caps = runtime.get_capabilities(wid).map_err(|e| e.to_string())?;
            let state = runtime.get_state();
            let payload = json!({
                "mode": state.mode,
                "platform": runtime.platform_capabilities(),
                "hotkey_registered": runtime.is_hotkey_registered(),
                "backends": caps,
            });
            Ok(text_result(&payload))
        }
        "create_cursor" => {
            let agent_id = req_str(args, "agent_id")?;
            let color = args
                .get("color")
                .and_then(Value::as_str)
                .and_then(CursorColor::from_hex);
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let task_progress = args
                .get("task_progress")
                .and_then(Value::as_u64)
                .map(|v| v.min(100) as u8);
            let character = parse_character_profile(args);
            let mut perms = AgentPermissions::default();
            if let Some(arr) = args.get("allowed_apps").and_then(Value::as_array) {
                let apps: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !apps.is_empty() {
                    perms.allowed_apps = Some(apps);
                }
            }
            if let Some(allow_desk) = args.get("allow_capture_desktop").and_then(Value::as_bool) {
                perms.allow_capture_desktop = allow_desk;
            }
            let cursor = runtime
                .create_cursor_with_profile(
                    agent_id,
                    color,
                    Some(perms),
                    task_id,
                    character,
                    task_progress,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "cursor": cursor })))
        }
        "destroy_cursor" => {
            let cursor_id = req_str(args, "cursor_id")?;
            runtime
                .destroy_cursor(cursor_id)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "destroyed": cursor_id })))
        }
        "acquire_window" => {
            let agent_id = req_str(args, "agent_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let cursor_id = args.get("cursor_id").and_then(Value::as_str);
            let lock_process = args
                .get("lock_process")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let info = runtime
                .acquire_window_opts(agent_id, window_id, cursor_id, lock_process)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "acquired": true, "window": info })))
        }
        "release_window" => {
            let agent_id = req_str(args, "agent_id")?;
            let window_id = req_window_id(args, "window_id")?;
            runtime
                .release_window(agent_id, window_id)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({
                "released": true,
                "window_id": window_id.canonical(),
            })))
        }
        "screenshot" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = args.get("cursor_id").and_then(Value::as_str);
            let window_id = opt_window_id(args, "window_id")?;
            let target_str = args
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("window");
            let target = match target_str {
                "window" => CaptureTarget::Window,
                "client" => CaptureTarget::Client,
                "desktop" => CaptureTarget::Desktop,
                "monitor" => CaptureTarget::Monitor {
                    monitor_id: args
                        .get("monitor_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
                "sub_rect" => {
                    let r = args
                        .get("rect")
                        .ok_or_else(|| "missing 'rect' for sub_rect capture".to_string())?;
                    CaptureTarget::SubRect {
                        rect: RectI32::new(
                            r.get("left").and_then(Value::as_i64).unwrap_or(0) as i32,
                            r.get("top").and_then(Value::as_i64).unwrap_or(0) as i32,
                            r.get("right").and_then(Value::as_i64).unwrap_or(0) as i32,
                            r.get("bottom").and_then(Value::as_i64).unwrap_or(0) as i32,
                        ),
                    }
                }
                "ui_element" => CaptureTarget::UiElement {
                    element_id: req_str(args, "element_id")?.to_string(),
                },
                other => return Err(format!("unknown capture target '{other}'")),
            };
            let format = match args
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("png")
            {
                "png" => ImageFormat::Png,
                "jpeg" | "jpg" => ImageFormat::Jpeg,
                other => return Err(format!("unknown image format '{other}'")),
            };
            let quality = args
                .get("quality")
                .and_then(Value::as_u64)
                .unwrap_or(80)
                .clamp(10, 100) as u8;
            let crop_rect = args.get("crop_rect").map(|r| {
                RectI32::new(
                    r.get("left").and_then(Value::as_i64).unwrap_or(0) as i32,
                    r.get("top").and_then(Value::as_i64).unwrap_or(0) as i32,
                    r.get("right").and_then(Value::as_i64).unwrap_or(0) as i32,
                    r.get("bottom").and_then(Value::as_i64).unwrap_or(0) as i32,
                )
            });
            let include_diff_overlay = args
                .get("include_diff_overlay")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let grid = args.get("grid").and_then(Value::as_bool).unwrap_or(false);
            let grid_step = args
                .get("grid_step")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(25, 500) as u32;
            let options = CaptureOptions {
                max_width: args
                    .get("max_width")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                max_height: args
                    .get("max_height")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                format,
                quality,
                crop_rect,
                include_diff_overlay,
                grid,
                grid_step,
                force_print_window: false,
            };
            let include_image = args
                .get("include_image")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let cap = runtime
                .screenshot(agent_id, cursor_id, window_id, target, options)
                .map_err(|e| e.to_string())?;

            let meta_json = json!({
                "untrusted_external_data": true,
                "status": cap.status,
                "meta": cap.meta,
                "mime_type": cap.mime_type,
                "pixel_digest": cap.pixel_digest,
                "diff": cap.diff,
                "png_bytes_len": cap.png_bytes.len(),
                "image_bytes_len": cap.png_bytes.len(),
            });

            let mut content = vec![json!({
                "type": "text",
                "text": meta_json.to_string(),
            })];
            if include_image
                && matches!(cap.status, CaptureStatus::Captured { .. })
                && !cap.png_bytes.is_empty()
            {
                content.push(json!({
                    "type": "image",
                    "mimeType": cap.mime_type,
                    "data": BASE64.encode(&cap.png_bytes),
                }));
            }
            Ok(json!({ "content": content }))
        }
        "get_ui_tree" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = args.get("cursor_id").and_then(Value::as_str);
            let window_id = req_window_id(args, "window_id")?;
            let max_depth = args.get("max_depth").and_then(Value::as_u64).unwrap_or(5) as usize;
            let max_nodes = args
                .get("max_nodes")
                .and_then(Value::as_u64)
                .unwrap_or(200) as usize;
            let compact = args
                .get("compact")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let tree = runtime
                .get_ui_tree(agent_id, cursor_id, window_id, max_depth, max_nodes)
                .map_err(|e| e.to_string())?;
            if compact {
                let mut total_nodes = 0usize;
                let mut elements = Vec::new();
                collect_compact_ui_elements(&tree.root, &mut total_nodes, &mut elements);
                let payload = json!({
                    "window_id": tree.window_id,
                    "captured_at_ms": tree.captured_at_ms,
                    "untrusted_external_data": tree.untrusted_external_data,
                    "compact": true,
                    "total_nodes": total_nodes,
                    "shown_nodes": elements.len(),
                    "elements": elements,
                });
                Ok(text_result(&payload))
            } else {
                Ok(text_result(&json!(tree)))
            }
        }
        "move" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let x = req_f64(args, "x")?;
            let y = req_f64(args, "y")?;
            let space = parse_coord_space(args)?;
            let snapshot_id = args.get("snapshot_id").and_then(Value::as_str);
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(3_000);
            let live = runtime
                .resolve_window(window_id)
                .map_err(|e| e.to_string())?;
            let (client_pt, _) = runtime
                .resolve_point(&live, PointF64::new(x, y), space, snapshot_id)
                .map_err(|e| e.to_string())?;
            if duration_ms > 0 {
                runtime
                    .smooth_slide_cursor(agent_id, cursor_id, window_id, client_pt, duration_ms)
                    .map_err(|e| e.to_string())?;
            }
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::Move {
                        x: client_pt.x,
                        y: client_pt.y,
                    },
                    snapshot_id,
                    false,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "click" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let x = req_f64(args, "x")?;
            let y = req_f64(args, "y")?;
            let button = parse_button(args)?;
            let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
            let space = parse_coord_space(args)?;
            let snapshot_id = args.get("snapshot_id").and_then(Value::as_str);
            let verify = args.get("verify").and_then(Value::as_bool).unwrap_or(false);
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(3_000);
            let wait_after_ms = args
                .get("wait_after_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(5_000);
            let live = runtime
                .resolve_window(window_id)
                .map_err(|e| e.to_string())?;
            let pre_title = live.title.clone();
            let (client_pt, _) = runtime
                .resolve_point(&live, PointF64::new(x, y), space, snapshot_id)
                .map_err(|e| e.to_string())?;
            if duration_ms > 0 {
                runtime
                    .smooth_slide_cursor(agent_id, cursor_id, window_id, client_pt, duration_ms)
                    .map_err(|e| e.to_string())?;
            }
            let action = if double {
                InputAction::DoubleClick {
                    x: client_pt.x,
                    y: client_pt.y,
                    button,
                }
            } else {
                InputAction::Click {
                    x: client_pt.x,
                    y: client_pt.y,
                    button,
                }
            };
            let outcome = runtime
                .execute_action(agent_id, cursor_id, window_id, action, snapshot_id, verify)
                .map_err(|e| e.to_string())?;
            let mut out_val = json!(outcome);
            if wait_after_ms > 0 {
                runtime
                    .wait_interruptible(Duration::from_millis(wait_after_ms))
                    .map_err(|e| e.to_string())?;
                let post_title = runtime
                    .resolve_window(window_id)
                    .map(|w| w.title)
                    .unwrap_or_default();
                let title_changed = post_title != pre_title;
                if let Some(obj) = out_val.as_object_mut() {
                    obj.insert("post_title".into(), json!(post_title));
                    obj.insert("title_changed".into(), json!(title_changed));
                }
            }
            Ok(text_result(&out_val))
        }
        "drag" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let from_x = req_f64(args, "from_x")?;
            let from_y = req_f64(args, "from_y")?;
            let to_x = req_f64(args, "to_x")?;
            let to_y = req_f64(args, "to_y")?;
            let button = parse_button(args)?;
            let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(8) as u32;
            let space = parse_coord_space(args)?;
            let snapshot_id = args.get("snapshot_id").and_then(Value::as_str);
            let live = runtime
                .resolve_window(window_id)
                .map_err(|e| e.to_string())?;
            let (from_pt, _) = runtime
                .resolve_point(&live, PointF64::new(from_x, from_y), space, snapshot_id)
                .map_err(|e| e.to_string())?;
            let (to_pt, _) = runtime
                .resolve_point(&live, PointF64::new(to_x, to_y), space, snapshot_id)
                .map_err(|e| e.to_string())?;
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::Drag {
                        from_x: from_pt.x,
                        from_y: from_pt.y,
                        to_x: to_pt.x,
                        to_y: to_pt.y,
                        button,
                        steps,
                    },
                    snapshot_id,
                    false,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "scroll" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let x = req_f64(args, "x")?;
            let y = req_f64(args, "y")?;
            let delta_x = args.get("delta_x").and_then(Value::as_i64).unwrap_or(0) as i32;
            let delta_y = args.get("delta_y").and_then(Value::as_i64).unwrap_or(-120) as i32;
            let space = parse_coord_space(args)?;
            let snapshot_id = args.get("snapshot_id").and_then(Value::as_str);
            let live = runtime
                .resolve_window(window_id)
                .map_err(|e| e.to_string())?;
            let (client_pt, _) = runtime
                .resolve_point(&live, PointF64::new(x, y), space, snapshot_id)
                .map_err(|e| e.to_string())?;
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::Scroll {
                        x: client_pt.x,
                        y: client_pt.y,
                        delta_x,
                        delta_y,
                    },
                    snapshot_id,
                    false,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "type_text" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let text = req_str(args, "text")?.to_string();
            let sensitive = args
                .get("sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verify = args.get("verify").and_then(Value::as_bool).unwrap_or(false);
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::TypeText { text, sensitive },
                    None,
                    verify,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "press_key" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let key = req_str(args, "key")?.to_string();
            let modifiers: Vec<String> = args
                .get("modifiers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::PressKey { key, modifiers },
                    None,
                    false,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "invoke_element" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = req_str(args, "cursor_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let element_id = req_str(args, "element_id")?.to_string();
            let action_kind = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("invoke");
            let element_action = match action_kind {
                "invoke" => ElementAction::Invoke,
                "set_value" => ElementAction::SetValue {
                    value: req_str(args, "value")?.to_string(),
                },
                "toggle" => ElementAction::Toggle,
                "expand" => ElementAction::Expand,
                "collapse" => ElementAction::Collapse,
                "scroll" => ElementAction::Scroll {
                    vertical: args.get("vertical").and_then(Value::as_i64).unwrap_or(0) as i32,
                    horizontal: args.get("horizontal").and_then(Value::as_i64).unwrap_or(0) as i32,
                },
                "select" => ElementAction::Select,
                other => return Err(format!("unknown invoke_element action '{other}'")),
            };
            let verify = args.get("verify").and_then(Value::as_bool).unwrap_or(true);
            let outcome = runtime
                .execute_action(
                    agent_id,
                    cursor_id,
                    window_id,
                    InputAction::InvokeElement {
                        element_id,
                        element_action,
                    },
                    None,
                    verify,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(outcome)))
        }
        "get_state" => {
            let state = runtime.get_state();
            let overlay = runtime.overlay_stats();
            let kernel = runtime.kernel_status();
            Ok(text_result(&json!({
                "state": state,
                "overlay": overlay,
                "kernel_mode": kernel.kernel_mode,
                "hotkey_registered": runtime.is_hotkey_registered(),
            })))
        }
        "pause" => {
            let agent_id = req_str(args, "agent_id")?;
            runtime.pause(agent_id);
            Ok(text_result(&json!({ "paused": agent_id })))
        }
        "resume" => {
            let agent_id = req_str(args, "agent_id")?;
            runtime.resume(agent_id).map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "resumed": agent_id })))
        }
        "emergency_stop" => {
            let reset = args.get("reset").and_then(Value::as_bool).unwrap_or(false);
            if reset {
                runtime.reset_emergency_stop();
                Ok(text_result(&json!({ "emergency_stopped": false })))
            } else {
                let reason = args
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("software emergency_stop tool call");
                let released_cursors = runtime.emergency_stop(reason);
                Ok(text_result(&json!({
                    "emergency_stopped": true,
                    "reason": reason,
                    "released_held_inputs": released_cursors,
                })))
            }
        }
        "get_events" => {
            let since_seq = args.get("since_seq").and_then(Value::as_u64);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let events = runtime.get_events(since_seq, limit.min(2048));
            Ok(text_result(&json!({
                "count": events.len(),
                "events": events,
            })))
        }
        "get_audit_log" => {
            let since_seq = args.get("since_seq").and_then(Value::as_u64);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let entries = runtime.get_audit_log(since_seq, limit.min(2048));
            Ok(text_result(&json!({
                "count": entries.len(),
                "entries": entries,
            })))
        }
        "get_locks" => {
            let locks = runtime.list_locks();
            Ok(text_result(&json!({
                "count": locks.len(),
                "locks": locks,
            })))
        }
        "acquire_resource" => {
            let agent_id = req_str(args, "agent_id")?;
            let resource = parse_resource_kind(args)?;
            let lock_mode = match args
                .get("lock_mode")
                .and_then(Value::as_str)
                .unwrap_or("exclusive_write")
            {
                "shared_read" => LockMode::SharedRead,
                "exclusive_write" => LockMode::ExclusiveWrite,
                other => return Err(format!("unknown lock_mode '{other}'")),
            };
            let wait_policy = match args.get("wait_timeout_ms").and_then(Value::as_u64) {
                Some(ms) if ms > 0 => LockWaitPolicy::WaitTimeout { timeout_ms: ms },
                _ => LockWaitPolicy::FailFast,
            };
            let grant = runtime
                .acquire_resource(agent_id, resource, lock_mode, wait_policy)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "granted": true, "lock": grant })))
        }
        "release_resource" => {
            let agent_id = req_str(args, "agent_id")?;
            let resource = parse_resource_kind(args)?;
            let released = runtime.release_resource(agent_id, &resource);
            Ok(text_result(&json!({
                "released": released,
                "resource": resource.canonical(),
            })))
        }
        "list_dialogs" => {
            let parent_id = req_window_id(args, "parent_window_id")?;
            let dialogs = runtime.list_dialogs(parent_id).map_err(|e| e.to_string())?;
            Ok(text_result(&json!({
                "untrusted_external_data": true,
                "parent_window_id": parent_id.canonical(),
                "count": dialogs.len(),
                "dialogs": dialogs,
            })))
        }
        "set_resume_policy" => {
            let agent_id = args.get("agent_id").and_then(Value::as_str);
            let policy = match req_str(args, "policy")? {
                "auto_after_idle_ms" => ResumePolicy::AutoAfterIdleMs {
                    idle_ms: args.get("idle_ms").and_then(Value::as_u64).unwrap_or(5_000),
                },
                "explicit_resume" => ResumePolicy::ExplicitResume,
                "replan" => ResumePolicy::Replan,
                "abort" => ResumePolicy::Abort,
                other => return Err(format!("unknown resume policy '{other}'")),
            };
            runtime.set_resume_policy(agent_id, policy);
            Ok(text_result(&json!({
                "agent_id": agent_id,
                "policy": policy,
            })))
        }
        "assign_window" => {
            let agent_id = req_str(args, "agent_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let color = args
                .get("color")
                .and_then(Value::as_str)
                .and_then(CursorColor::from_hex);
            let auto_create_cursor = args
                .get("auto_create_cursor")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let character = parse_character_profile(args);
            let permissions = parse_allowed_ops(args)?;
            let (cursor, window) = runtime
                .assign_window(
                    agent_id,
                    window_id,
                    task_id,
                    permissions,
                    character,
                    color,
                    auto_create_cursor,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({
                "assigned": true,
                "kernel_mode": runtime.kernel_mode(),
                "cursor": cursor,
                "window": window,
            })))
        }
        "unassign_window" => {
            let agent_id = req_str(args, "agent_id")?;
            let window_id = req_window_id(args, "window_id")?;
            runtime
                .unassign_window(agent_id, window_id)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({
                "unassigned": true,
                "agent_id": agent_id,
                "window_id": window_id.canonical(),
            })))
        }
        "handoff_window" => {
            let from_agent_id = req_str(args, "from_agent_id")?;
            let to_agent_id = req_str(args, "to_agent_id")?;
            let window_id = req_window_id(args, "window_id")?;
            let to_task_id = args
                .get("to_task_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let color = args
                .get("color")
                .and_then(Value::as_str)
                .and_then(CursorColor::from_hex);
            let note = args
                .get("note")
                .and_then(Value::as_str)
                .map(str::to_string);
            let character = parse_character_profile(args);
            let outcome = runtime
                .handoff_window(
                    from_agent_id,
                    to_agent_id,
                    window_id,
                    to_task_id,
                    character,
                    color,
                    note,
                )
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({
                "handed_off": true,
                "handoff": outcome,
            })))
        }
        "update_task_progress" => {
            let agent_id = req_str(args, "agent_id")?;
            let cursor_id = args.get("cursor_id").and_then(Value::as_str);
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let progress = args
                .get("progress")
                .and_then(Value::as_u64)
                .map(|v| v.min(100) as u8);
            let activity_label = args
                .get("activity_label")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cursor = runtime
                .update_task_progress(agent_id, cursor_id, task_id, progress, activity_label)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "cursor": cursor })))
        }
        "get_kernel_status" => {
            let status = runtime.kernel_status();
            Ok(text_result(&json!(status)))
        }
        "register_cdp_endpoint" => {
            let endpoint_id = req_str(args, "endpoint_id")?.to_string();
            let host = args
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("127.0.0.1")
                .to_string();
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing numeric 'port'".to_string())? as u16;
            let matched_apps = args
                .get("matched_apps")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let title_filter = args
                .get("title_filter")
                .and_then(Value::as_str)
                .map(str::to_string);
            let registered = runtime
                .register_cdp_endpoint(CdpEndpointConfig {
                    endpoint_id,
                    host,
                    port,
                    matched_apps,
                    title_filter,
                })
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!({ "registered": true, "endpoint": registered })))
        }
        "register_adapter" => {
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing numeric 'port'".to_string())? as u16;
            let auth_token = args
                .get("auth_token")
                .and_then(Value::as_str)
                .map(str::to_string);
            let info = if args.get("preset").and_then(Value::as_str) == Some("blender_ipc") {
                let adapter =
                    JsonRpcAppAdapter::blender_ipc(port, auth_token).map_err(|e| e.to_string())?;
                runtime.register_adapter(std::sync::Arc::new(adapter))
            } else {
                let adapter_id = req_str(args, "adapter_id")?.to_string();
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&adapter_id)
                    .to_string();
                let host = args
                    .get("host")
                    .and_then(Value::as_str)
                    .unwrap_or("127.0.0.1")
                    .to_string();
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/rpc")
                    .to_string();
                let matched_apps: Vec<String> = args
                    .get("matched_apps")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let semantic_actions: Vec<String> = args
                    .get("semantic_actions")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                runtime
                    .register_jsonrpc_adapter(JsonRpcAppAdapterConfig {
                        adapter_id,
                        name,
                        host,
                        port,
                        path,
                        matched_apps,
                        semantic_actions,
                        auth_token,
                    })
                    .map_err(|e| e.to_string())?
            };
            Ok(text_result(&json!({ "registered": true, "adapter": info })))
        }
        "list_adapters" => {
            let adapters = runtime.list_adapters();
            let cdp_endpoints = runtime.list_cdp_endpoints();
            Ok(text_result(&json!({
                "adapters": adapters,
                "cdp_endpoints": cdp_endpoints,
            })))
        }
        "replay_audit_log" => {
            let path = req_str(args, "path")?;
            let mode = match args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("visual")
            {
                "visual" => ReplayMode::Visual,
                "execute" => ReplayMode::Execute,
                other => return Err(format!("unknown replay mode '{other}'")),
            };
            let speed_scale = args
                .get("speed_scale")
                .and_then(Value::as_f64)
                .unwrap_or(1.0);
            let summary = runtime
                .replay_audit_log(Path::new(path), mode, speed_scale)
                .map_err(|e| e.to_string())?;
            Ok(text_result(&json!(summary)))
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn text_result(val: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": val.to_string() }]
    })
}

fn collect_compact_ui_elements(
    node: &UiElementNode,
    total_nodes: &mut usize,
    out: &mut Vec<Value>,
) {
    *total_nodes += 1;

    let is_hidden_empty = node.offscreen && node.bounding_rect.is_empty();
    let has_patterns = !node.supported_patterns.is_empty();
    let has_name = !node.name.trim().is_empty();
    let has_auto_id = !node.automation_id.trim().is_empty();
    let has_value = node.value.as_deref().is_some_and(|v| !v.trim().is_empty());

    if !is_hidden_empty && (has_patterns || has_name || has_auto_id || has_value) {
        let mut obj = serde_json::Map::new();
        obj.insert("element_id".into(), json!(node.element_id));
        obj.insert("control_type".into(), json!(node.control_type));
        if !node.name.is_empty() {
            obj.insert("name".into(), json!(node.name));
        }
        if !node.automation_id.is_empty() {
            obj.insert("automation_id".into(), json!(node.automation_id));
        }
        if has_patterns {
            obj.insert("patterns".into(), json!(node.supported_patterns));
        }
        if let Some(ref v) = node.value {
            if !v.is_empty() {
                obj.insert("value".into(), json!(v));
            }
        }
        if let Some(ref ts) = node.toggle_state {
            if !ts.is_empty() {
                obj.insert("toggle_state".into(), json!(ts));
            }
        }
        if !node.bounding_rect.is_empty() {
            let r = node.bounding_rect;
            obj.insert("rect".into(), json!([r.left, r.top, r.right, r.bottom]));
        }
        out.push(Value::Object(obj));
    }

    for child in &node.children {
        collect_compact_ui_elements(child, total_nodes, out);
    }
}

fn req_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing required string argument '{field}'"))
}

fn req_f64(args: &Value, field: &str) -> Result<f64, String> {
    args.get(field)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("missing required numeric argument '{field}'"))
}

fn req_window_id(args: &Value, field: &str) -> Result<WindowId, String> {
    let raw = req_str(args, field)?;
    raw.parse::<WindowId>().map_err(|e| e.to_string())
}

fn opt_window_id(args: &Value, field: &str) -> Result<Option<WindowId>, String> {
    match args.get(field).and_then(Value::as_str) {
        Some(raw) => raw.parse::<WindowId>().map(Some).map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

fn parse_coord_space(args: &Value) -> Result<CoordinateSpace, String> {
    match args
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("client")
    {
        "client" => Ok(CoordinateSpace::Client),
        "window" => Ok(CoordinateSpace::Window),
        "desktop_absolute" => Ok(CoordinateSpace::DesktopAbsolute),
        "monitor" => Ok(CoordinateSpace::Monitor),
        "capture_image" => Ok(CoordinateSpace::CaptureImage),
        "normalized" => Ok(CoordinateSpace::Normalized),
        other => Err(format!("unknown coord_space '{other}'")),
    }
}

fn parse_button(args: &Value) -> Result<MouseButton, String> {
    match args
        .get("button")
        .and_then(Value::as_str)
        .unwrap_or("left")
    {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => Err(format!("unknown mouse button '{other}'")),
    }
}

fn parse_resource_kind(args: &Value) -> Result<ResourceKind, String> {
    match req_str(args, "resource_kind")? {
        "window" => Ok(ResourceKind::Window {
            window_id: req_window_id(args, "window_id")?,
        }),
        "ui_element" => Ok(ResourceKind::UiElement {
            window_id: req_window_id(args, "window_id")?,
            element_id: req_str(args, "element_id")?.to_string(),
        }),
        "process" => {
            let pid = args
                .get("pid")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing numeric 'pid' for process resource".to_string())?
                as u32;
            Ok(ResourceKind::Process { pid })
        }
        "app_session" => Ok(ResourceKind::AppSession {
            app_name: req_str(args, "app_name")?.to_string(),
        }),
        "clipboard" => Ok(ResourceKind::Clipboard),
        "foreground_focus" => Ok(ResourceKind::ForegroundFocus),
        "physical_input" => Ok(ResourceKind::PhysicalInput),
        "display_configuration" => Ok(ResourceKind::DisplayConfiguration),
        other => Err(format!("unknown resource_kind '{other}'")),
    }
}

fn parse_character_profile(args: &Value) -> Option<CharacterProfile> {
    let character_id = args
        .get("character_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let character_name = args
        .get("character_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let icon_path = args
        .get("icon_path")
        .and_then(Value::as_str)
        .map(str::to_string);
    if character_id.is_some() || character_name.is_some() || icon_path.is_some() {
        Some(CharacterProfile {
            character_id,
            character_name,
            icon_path,
        })
    } else {
        None
    }
}

fn parse_allowed_ops(args: &Value) -> Result<Option<AgentPermissions>, String> {
    let Some(arr) = args.get("allowed_ops").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut perms = AgentPermissions::default();
    perms.allowed_ops.clear();
    for v in arr {
        let s = v
            .as_str()
            .ok_or_else(|| "allowed_ops elements must be strings".to_string())?;
        let op = match s {
            "move" => AllowedOp::Move,
            "click" => AllowedOp::Click,
            "double_click" => AllowedOp::DoubleClick,
            "mouse_down_up" => AllowedOp::MouseDownUp,
            "drag" => AllowedOp::Drag,
            "scroll" => AllowedOp::Scroll,
            "type_text" => AllowedOp::TypeText,
            "press_key" => AllowedOp::PressKey,
            "key_combo" => AllowedOp::KeyCombo,
            "invoke_element" => AllowedOp::InvokeElement,
            "screenshot" => AllowedOp::Screenshot,
            "read_ui_tree" => AllowedOp::ReadUiTree,
            other => return Err(format!("unknown or disallowed allowed_op '{other}'")),
        };
        perms.allowed_ops.insert(op);
    }
    Ok(Some(perms))
}
