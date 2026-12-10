use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crunch_mouse_core::{
    AdapterInfo, AllowedOp, AppAdapter, BackendKind, CoreError, ExecutionOutcome, InputAction,
    SideEffectReport, VerificationStatus, WindowInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cdp::{connect_loopback, decode_chunked, validate_loopback_host};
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
        if config.matched_apps.is_empty() {
            return Err(CoreError::InvalidCoordinate {
                reason: "adapter matched_apps must not be empty".into(),
            });
        }
        Ok(Self {
            config,
            next_id: AtomicU64::new(1),
            probe,
        })
    }

    /// Reference preset for Blender's local Python IPC bridge (Windows, Linux, and macOS).
    pub fn blender_ipc(port: u16, auth_token: Option<String>) -> Result<Self, CoreError> {
        Self::new(JsonRpcAppAdapterConfig {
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
                "invoke_operator".into(),
            ],
            auth_token,
        })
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
        let start = Instant::now();
        let before_cursor = self.probe.physical_cursor_pos();
        let before_fg = self.probe.foreground_window();

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "crunch_mouse.execute",
            "params": {
                "adapter_id": self.config.adapter_id,
                "window_id": window.window_id.canonical(),
                "app_name": window.app_name,
                "title": window.title,
                "action": action,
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

        stream
            .write_all(req.as_bytes())
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("adapter HTTP POST write failed: {e}"),
            })?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("adapter HTTP POST read failed: {e}"),
            })?;

        let text = String::from_utf8_lossy(&raw);
        let (headers, resp_body) =
            text.split_once("\r\n\r\n")
                .ok_or_else(|| CoreError::BackendExecutionFailed {
                    backend: "app_adapter".into(),
                    message: "malformed HTTP response from AppAdapter".into(),
                })?;
        let status_line = headers.lines().next().unwrap_or("");
        if status_line.contains(" 401 ") || status_line.contains(" 403 ") {
            return Err(CoreError::PermissionDenied {
                agent_id: self.config.adapter_id.clone(),
                operation: action.name().into(),
                reason: format!("AppAdapter rejected credentials: '{status_line}'"),
            });
        }
        if !status_line.contains(" 200 ") && !status_line.ends_with(" 200") {
            return Err(CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("AppAdapter HTTP error: '{status_line}'"),
            });
        }

        let decoded = if headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            decode_chunked(resp_body)
        } else {
            resp_body.to_string()
        };

        let parsed: Value =
            serde_json::from_str(&decoded).map_err(|e| CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("invalid JSON-RPC response from AppAdapter: {e}"),
            })?;

        if let Some(err) = parsed.get("error") {
            return Err(CoreError::BackendExecutionFailed {
                backend: "app_adapter".into(),
                message: format!("AppAdapter JSON-RPC error: {err}"),
            });
        }

        let evidence = parsed
            .pointer("/result/evidence")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("app_adapter:{}:{}", self.config.adapter_id, action.name()));

        let after_cursor = self.probe.physical_cursor_pos();
        let after_fg = self.probe.foreground_window();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::AppAdapter,
            dispatched: true,
            verification: VerificationStatus::Verified { evidence },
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
