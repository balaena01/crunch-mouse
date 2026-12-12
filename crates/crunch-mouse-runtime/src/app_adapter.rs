use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crunch_mouse_core::{
    AdapterInfo, AllowedOp, AppAdapter, BackendKind, CoreError, ElementAction, ExecutionOutcome,
    InputAction, SideEffectReport, VerificationStatus, WindowInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cdp::{connect_loopback, validate_loopback_host, IO_TIMEOUT};
use crate::platform::{NoopSideEffectProbe, SideEffectProbe};

fn default_rpc_path() -> String {
    "/rpc".to_string()
}

/// Configuration for a loopback JSON-RPC 2.0 application adapter (FR-005 / FR-028 / Phase 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcAppAdapterConfig {
    pub adapter_id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default = "default_rpc_path")]
    pub path: String,
    pub matched_apps: Vec<String>,
    #[serde(default)]
    pub semantic_actions: Vec<String>,
    #[serde(default)]
    pub auth_token: Option<String>,
}

/// Pluggable loopback JSON-RPC 2.0 `AppAdapter` implementation for OpenGL/Vulkan/CAD/DAW apps
/// (such as Blender) that expose a local IPC server instead of OS accessibility controls.
pub struct JsonRpcAppAdapter {
    config: JsonRpcAppAdapterConfig,
    next_id: AtomicU64,
    probe: Arc<dyn SideEffectProbe>,
}

impl JsonRpcAppAdapter {
    pub fn new(config: JsonRpcAppAdapterConfig) -> Result<Self, CoreError> {
        Self::with_probe(config, Arc::new(NoopSideEffectProbe))
    }

    pub fn with_probe(
        mut config: JsonRpcAppAdapterConfig,
        probe: Arc<dyn SideEffectProbe>,
    ) -> Result<Self, CoreError> {
        config.host = validate_loopback_host(&config.host)?;
        if config.port == 0 {
            return Err(CoreError::InvalidCoordinate {
                reason: "adapter port must be non-zero".into(),
            });
        }
        if config.path.is_empty() || !config.path.starts_with('/') {
            config.path = format!("/{}", config.path);
        }
        if config.path.len() > 1024
            || !config.path.bytes().all(|b| b.is_ascii_graphic())
            || config.path.contains(['?', '#'])
            || config.path.starts_with("//")
            || config
                .auth_token
                .as_ref()
                .is_some_and(|s| !s.bytes().all(|b| b.is_ascii_graphic()))
            || config.adapter_id.trim().is_empty()
            || config.matched_apps.iter().any(|s| s.trim().is_empty())
        {
            return Err(CoreError::InvalidCoordinate {
                reason: "Invalid adapter settings / アプリ連携の指定が無効です".into(),
            });
        }
        if config.matched_apps.is_empty() {
            return Err(CoreError::InvalidCoordinate {
                reason: "adapter matched_apps must not be empty".into(),
            });
        }
        config.semantic_actions.retain(|op| matches!(
            op.as_str(),
            "render_preview" | "fit_view" | "toggle_grid" | "select_object" | "select_item"
                | "select_layer" | "select_tab" | "set_tool" | "set_mode" | "set_zoom" | "transform"
        ));
        Ok(Self {
            config,
            next_id: AtomicU64::new(1),
            probe,
        })
    }

    // Forward only typed commands. Never pass executable code or arbitrary operator IDs.
    fn semantic_request(&self, action: &InputAction) -> Result<Option<Value>, CoreError> {
        let InputAction::InvokeElement {
            element_id,
            element_action,
        } = action
        else {
            return Ok(None);
        };
        let Some(address) = element_id.strip_prefix("adapter:") else {
            return Ok(None);
        };
        let (adapter, operation) = address.split_once(':').ok_or(CoreError::TargetMismatch)?;
        if self.config.adapter_id != adapter
            || !self.config.semantic_actions.iter().any(|s| s == operation)
        {
            return Err(CoreError::TargetMismatch);
        }
        let argument = match (operation, element_action) {
            ("render_preview" | "fit_view" | "toggle_grid", ElementAction::Invoke) => Value::Null,
            (
                "select_object" | "select_item" | "select_layer" | "select_tab" | "set_tool"
                | "set_mode",
                ElementAction::SetValue { value },
            ) if !value.trim().is_empty()
                && value.len() <= 256
                && !value.chars().any(char::is_control) =>
            {
                json!(value)
            }
            ("set_zoom", ElementAction::SetValue { value }) => {
                let zoom = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| (0.01..=100.0).contains(v))
                    .ok_or(CoreError::TargetMismatch)?;
                json!(zoom)
            }
            ("transform", ElementAction::SetValue { value }) if value.len() <= 128 => {
                let vector: [f64; 3] =
                    serde_json::from_str(value).map_err(|_| CoreError::TargetMismatch)?;
                if !vector.iter().all(|v| v.is_finite() && v.abs() <= 1e6) {
                    return Err(CoreError::TargetMismatch);
                }
                json!(vector)
            }
            _ => return Err(CoreError::TargetMismatch),
        };
        Ok(Some(
            json!({"action": "semantic", "operation": operation, "value": argument}),
        ))
    }

    /// Reference preset for Blender's local Python IPC bridge (Windows, Linux, and macOS).
    pub fn blender_ipc(port: u16, auth_token: Option<String>) -> Result<Self, CoreError> {
        Self::blender_ipc_with_probe(port, auth_token, Arc::new(NoopSideEffectProbe))
    }

    pub fn blender_ipc_with_probe(
        port: u16,
        auth_token: Option<String>,
        probe: Arc<dyn SideEffectProbe>,
    ) -> Result<Self, CoreError> {
        Self::with_probe(
            JsonRpcAppAdapterConfig {
                adapter_id: "blender_ipc".into(),
                name: "Blender Local IPC Adapter".into(),
                host: "127.0.0.1".into(),
                port,
                path: "/rpc".into(),
                matched_apps: vec!["blender.exe".into(), "blender".into(), "Blender".into()],
                semantic_actions: vec![
                    "select_object".into(),
                    "transform".into(),
                    "set_mode".into(),
                    "render_preview".into(),
                ],
                auth_token,
            },
            probe,
        )
    }
}

impl AppAdapter for JsonRpcAppAdapter {
    fn info(&self) -> AdapterInfo {
        AdapterInfo {
            adapter_id: self.config.adapter_id.clone(),
            name: self.config.name.clone(),
            matched_apps: self.config.matched_apps.clone(),
            endpoint: Some(format!(
                "http://{}:{}{}",
                self.config.host, self.config.port, self.config.path
            )),
            non_interfering: true,
            supported_ops: vec![
                AllowedOp::Move,
                AllowedOp::Click,
                AllowedOp::DoubleClick,
                AllowedOp::MouseDownUp,
                AllowedOp::Drag,
                AllowedOp::Scroll,
                AllowedOp::TypeText,
                AllowedOp::PressKey,
                AllowedOp::KeyCombo,
                AllowedOp::InvokeElement,
            ],
            semantic_actions: self.config.semantic_actions.clone(),
        }
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_checked(window, action, &|| Ok(()))
    }

    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &crunch_mouse_core::DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        if !self.matches_window(window) {
            return Err(CoreError::TargetMismatch);
        }
        let semantic = self.semantic_request(action)?;
        check()?;
        let start = Instant::now();
        let before_cursor = self.probe.physical_cursor_pos();
        let before_fg = self.probe.foreground_window();

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let canonical = window.window_id.canonical();
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "crunch_mouse.execute",
            "params": {
                "adapter_id": self.config.adapter_id,
                "window_id": canonical,
                "app_name": window.app_name,
                "title": window.title,
                "action": semantic.clone().unwrap_or_else(|| json!(action)),
            }
        })
        .to_string();

        let mut stream = connect_loopback(&self.config.host, self.config.port).map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: e.to_string(),
            }
        })?;

        let mut req = format!(
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.config.path,
            self.config.host,
            self.config.port,
            body.len()
        );
        if let Some(ref token) = self.config.auth_token {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(&body);

        check()?;
        stream
            .write_all(req.as_bytes())
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("adapter HTTP POST write failed: {e}"),
            })?;

        let uncertain = || CoreError::DeliveryUncertain {
            backend: "app_adapter".into(),
        };
        let (code, bytes) = crate::loopback::read_response(stream, 256 * 1024, IO_TIMEOUT)
            .map_err(|_| uncertain())?;
        if matches!(code, 401 | 403) {
            return Err(CoreError::PermissionDenied {
                agent_id: self.config.adapter_id.clone(),
                operation: action.name().into(),
                reason: "Adapter denied the request / アプリが要求を拒否しました".into(),
            });
        }
        if code != 200 {
            return Err(uncertain());
        }
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| uncertain())?;
        let result = &parsed["result"];
        if parsed.get("id").and_then(Value::as_u64) != Some(id)
            || parsed["jsonrpc"] != "2.0"
            || parsed.get("error").is_some()
            || result["ok"] != true
            || result.get("window_id").is_some_and(|v| v != &canonical)
            || result
                .get("adapter_id")
                .is_some_and(|v| v != &self.config.adapter_id)
            || semantic.as_ref().is_some_and(|request| {
                result["operation"] != request["operation"]
                    || result["window_id"] != canonical
                    || result["adapter_id"] != self.config.adapter_id
            })
        {
            return Err(uncertain());
        }
        // Preserve legacy evidence codes. Never copy free-form bridge text into audit logs.
        let verification = result["evidence"].as_str()
            .filter(|s| !s.is_empty() && s.len() <= 64
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
            .map(|s| VerificationStatus::Verified { evidence: s.to_owned() })
            .unwrap_or_else(|| VerificationStatus::Unverified {
                reason: "Adapter acknowledged the request. Check the result. / アプリが要求を受け付けました。結果は未確認です。".into(),
            });

        let after_cursor = self.probe.physical_cursor_pos();
        let after_fg = self.probe.foreground_window();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::AppAdapter,
            dispatched: true,
            verification,
            side_effects: SideEffectReport {
                moved_physical_cursor: before_cursor.is_some() && before_cursor != after_cursor,
                changed_foreground_window: before_fg.is_some() && before_fg != after_fg,
                modified_clipboard: false,
                dispatched_to_target: true,
                may_have_executed: true,
                focus_warning: None,
            },
            latency_ms,
            diff: None,
        })
    }
}
