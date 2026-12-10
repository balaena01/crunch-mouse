use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CaptureResult, CaptureStatus, CoreError,
    ElementAction, EngineState, ExecutionOutcome, ImageFormat, InputAction, InputBackend,
    MouseButton, RectI32, SideEffectReport, SizeU32, SnapshotMeta, UiElementNode, UiTreeSnapshot,
    VerificationStatus, WindowInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::image_ops::fnv1a_64;
use crate::platform::{NoopSideEffectProbe, SideEffectProbe};

fn cdp_err(message: impl Into<String>) -> CoreError {
    CoreError::BackendExecutionFailed {
        backend: "cdp".into(),
        message: message.into(),
    }
}

const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Configuration for a local loopback Chrome DevTools Protocol (CDP) endpoint (FR-005 / FR-028).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpEndpointConfig {
    pub endpoint_id: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub matched_apps: Vec<String>,
    #[serde(default)]
    pub title_filter: Option<String>,
}

impl CdpEndpointConfig {
    pub fn default_browser_apps() -> Vec<String> {
        vec![
            // Windows
            "chrome.exe".into(),
            "msedge.exe".into(),
            "code.exe".into(),
            "electron.exe".into(),
            // Linux
            "chrome".into(),
            "google-chrome".into(),
            "chromium".into(),
            "chromium-browser".into(),
            "msedge".into(),
            "microsoft-edge".into(),
            "code".into(),
            "electron".into(),
            // macOS
            "Google Chrome".into(),
            "Chromium".into(),
            "Microsoft Edge".into(),
            "Visual Studio Code".into(),
            "Electron".into(),
        ]
    }

    pub fn normalized(mut self) -> Result<Self, CoreError> {
        self.host = validate_loopback_host(&self.host)?;
        if self.port == 0 {
            return Err(CoreError::InvalidCoordinate {
                reason: "CDP port must be non-zero".into(),
            });
        }
        if self.matched_apps.is_empty() {
            self.matched_apps = Self::default_browser_apps();
        }
        Ok(self)
    }

    pub fn matches_window(&self, window: &WindowInfo) -> bool {
        let lower_app = window.app_name.to_ascii_lowercase();
        let app_match = self
            .matched_apps
            .iter()
            .any(|a| a.to_ascii_lowercase() == lower_app);
        if !app_match {
            return false;
        }
        if let Some(ref tf) = self.title_filter {
            if !tf.is_empty()
                && !window
                    .title
                    .to_ascii_lowercase()
                    .contains(&tf.to_ascii_lowercase())
            {
                return false;
            }
        }
        true
    }
}

/// Validates that a host is strictly local loopback (`127.0.0.1`, `localhost`, `::1`) per FR-028.
pub fn validate_loopback_host(host: &str) -> Result<String, CoreError> {
    let trimmed = host.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "127.0.0.1" | "localhost" | "::1" | "[::1]" => Ok(if lower == "[::1]" {
            "::1".to_string()
        } else {
            lower
        }),
        _ => Err(CoreError::PermissionDenied {
            agent_id: "system".into(),
            operation: "connect_local_endpoint".into(),
            reason: format!(
                "non-loopback host '{trimmed}' is rejected by FR-028 loopback-only policy"
            ),
        }),
    }
}

/// Non-interfering Chrome DevTools Protocol (CDP) backend for Chrome/Edge/VS Code/Electron (Phase 4).
///
/// Connects exclusively over loopback (`127.0.0.1` / `localhost` / `::1`), discovers targets via
/// `/json/list`, and sends `Input.*`, `Page.captureScreenshot`, `Accessibility.getFullAXTree`,
/// and `DOM.getDocument` commands over RFC 6455 WebSocket without touching physical cursor or focus.
#[derive(Clone)]
pub struct CdpBackend {
    endpoints: Arc<RwLock<Vec<CdpEndpointConfig>>>,
    next_id: Arc<AtomicU64>,
    probe: Arc<dyn SideEffectProbe>,
}

impl Default for CdpBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CdpBackend {
    pub fn new() -> Self {
        Self::with_probe(Arc::new(NoopSideEffectProbe))
    }

    pub fn with_probe(probe: Arc<dyn SideEffectProbe>) -> Self {
        Self {
            endpoints: Arc::new(RwLock::new(Vec::new())),
            next_id: Arc::new(AtomicU64::new(0)),
            probe,
        }
    }

    pub fn register_endpoint(&self, cfg: CdpEndpointConfig) -> Result<CdpEndpointConfig, CoreError> {
        let cfg = cfg.normalized()?;
        let mut guard = self.endpoints.write().unwrap();
        guard.retain(|e| e.endpoint_id != cfg.endpoint_id);
        guard.push(cfg.clone());
        Ok(cfg)
    }

    pub fn unregister_endpoint(&self, endpoint_id: &str) -> bool {
        let mut guard = self.endpoints.write().unwrap();
        let before = guard.len();
        guard.retain(|e| e.endpoint_id != endpoint_id);
        guard.len() < before
    }

    pub fn list_endpoints(&self) -> Vec<CdpEndpointConfig> {
        self.endpoints.read().unwrap().clone()
    }

    pub fn match_endpoint(&self, window: &WindowInfo) -> Option<CdpEndpointConfig> {
        self.endpoints
            .read()
            .unwrap()
            .iter()
            .find(|e| e.matches_window(window))
            .cloned()
    }

    fn next_msg_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn connect_for_window(&self, window: &WindowInfo) -> Result<WsClient, CoreError> {
        let ep = self
            .match_endpoint(window)
            .ok_or_else(|| CoreError::NoCompatibleBackend {
                reason: format!("no CDP endpoint registered for '{}'", window.app_name),
            })?;
        let targets = fetch_cdp_targets(&ep.host, ep.port)?;
        let ws_url = select_target_ws_url(&targets, window, ep.title_filter.as_deref())
            .ok_or_else(|| {
                cdp_err(format!(
                    "no debuggable CDP page target found on {}:{}",
                    ep.host, ep.port
                ))
            })?;
        WsClient::connect(&ws_url)
    }

    fn send_cdp(&self, ws: &mut WsClient, method: &str, params: Value) -> Result<Value, CoreError> {
        let id = self.next_msg_id();
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        ws.send_text(&payload.to_string())?;
        let deadline = Instant::now() + IO_TIMEOUT;
        while Instant::now() < deadline {
            let txt = ws.read_text()?;
            let val: Value = serde_json::from_str(&txt)
                .map_err(|e| cdp_err(format!("invalid CDP JSON response: {e}")))?;
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = val.get("error") {
                    return Err(cdp_err(format!("CDP error on '{method}': {err}")));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(cdp_err(format!(
            "timed out waiting for CDP response to '{method}'"
        )))
    }

    /// Captures a window via CDP `Page.captureScreenshot` without stealing focus (FR-009 / Phase 4).
    pub fn capture_screenshot(
        &self,
        window: &WindowInfo,
        format: ImageFormat,
        quality: u8,
    ) -> Result<CaptureResult, CoreError> {
        let mut ws = self.connect_for_window(window)?;
        let params = match format {
            ImageFormat::Png => json!({ "format": "png" }),
            ImageFormat::Jpeg => json!({ "format": "jpeg", "quality": quality.clamp(10, 100) }),
        };
        let res = self.send_cdp(&mut ws, "Page.captureScreenshot", params)?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| cdp_err("CDP Page.captureScreenshot returned no 'data'"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| cdp_err(format!("invalid base64 from Page.captureScreenshot: {e}")))?;
        let digest = fnv1a_64(&bytes);
        let capture_rect = if window.client_rect.is_empty() {
            window.window_rect
        } else {
            window.client_rect
        };
        let (img_w, img_h) = parse_image_dimensions(&bytes, format).unwrap_or((
            capture_rect.width().max(1) as u32,
            capture_rect.height().max(1) as u32,
        ));
        let meta = SnapshotMeta {
            snapshot_id: String::new(),
            window_id: window.window_id,
            window_rect: window.window_rect,
            client_rect: window.client_rect,
            capture_rect,
            image_size: SizeU32::new(img_w, img_h),
            dpi: window.dpi,
            generation: 0,
            captured_at_ms: EngineState::now_ms(),
        };
        Ok(CaptureResult {
            status: CaptureStatus::Captured {
                method: "cdp_page_capture".into(),
            },
            meta: Some(meta),
            png_bytes: bytes,
            mime_type: format.mime_type().to_string(),
            pixel_digest: Some(digest),
            diff: None,
        })
    }

    /// Reads the structured accessibility/DOM tree via CDP, tagged `untrusted_external_data = true` (FR-011 / FR-026).
    pub fn get_ui_tree(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_elements: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let mut ws = self.connect_for_window(window)?;
        let max_depth = max_depth.clamp(1, 32);
        let max_elements = max_elements.clamp(1, 2000);

        let (root, count) = match self.send_cdp(&mut ws, "Accessibility.getFullAXTree", json!({})) {
            Ok(val) if val.get("nodes").and_then(Value::as_array).is_some() => {
                build_ax_tree(val.get("nodes").unwrap().as_array().unwrap(), max_depth, max_elements)
            }
            _ => {
                let dom = self.send_cdp(
                    &mut ws,
                    "DOM.getDocument",
                    json!({ "depth": max_depth as i64 }),
                )?;
                let root_node = dom.get("root").cloned().unwrap_or(Value::Null);
                let mut count = 0usize;
                let tree = build_dom_tree(&root_node, 0, max_depth, max_elements, &mut count, None);
                (tree, count)
            }
        };

        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
        })
    }
}

impl InputBackend for CdpBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Cdp
    }

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities {
        if let Some(ep) = self.match_endpoint(window) {
            BackendCapabilities {
                kind: BackendKind::Cdp,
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
                non_interfering: true,
                supports_unicode_text: true,
                supports_background_window: true,
                notes: vec![format!(
                    "Loopback CDP endpoint '{}' at {}:{}",
                    ep.endpoint_id, ep.host, ep.port
                )],
            }
        } else {
            BackendCapabilities {
                kind: BackendKind::Cdp,
                supported_ops: Vec::new(),
                non_interfering: true,
                supports_unicode_text: true,
                supports_background_window: true,
                notes: vec!["No matching loopback CDP endpoint registered".into()],
            }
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

        let mut ws = self.connect_for_window(window)?;
        let evidence = match action {
            InputAction::Move { x, y } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": x, "y": y }),
                )?;
                "cdp_mouse_moved".to_string()
            }
            InputAction::Click { x, y, button } => {
                let btn = cdp_button(*button);
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": x, "y": y }),
                )?;
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": 1 }),
                )?;
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": 1 }),
                )?;
                "cdp_click_dispatched".to_string()
            }
            InputAction::DoubleClick { x, y, button } => {
                let btn = cdp_button(*button);
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": x, "y": y }),
                )?;
                for click_count in [1, 2] {
                    self.send_cdp(
                        &mut ws,
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": click_count }),
                    )?;
                    self.send_cdp(
                        &mut ws,
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": click_count }),
                    )?;
                }
                "cdp_double_click_dispatched".to_string()
            }
            InputAction::MouseDown { x, y, button } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mousePressed", "x": x, "y": y, "button": cdp_button(*button), "clickCount": 1 }),
                )?;
                "cdp_mouse_down".to_string()
            }
            InputAction::MouseUp { x, y, button } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseReleased", "x": x, "y": y, "button": cdp_button(*button), "clickCount": 1 }),
                )?;
                "cdp_mouse_up".to_string()
            }
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
            } => {
                let btn = cdp_button(*button);
                let n = (*steps).clamp(1, 32);
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": from_x, "y": from_y }),
                )?;
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mousePressed", "x": from_x, "y": from_y, "button": btn, "clickCount": 1 }),
                )?;
                for s in 1..=n {
                    let t = f64::from(s) / f64::from(n);
                    let ix = f64::from(*from_x) + f64::from(to_x - from_x) * t;
                    let iy = f64::from(*from_y) + f64::from(to_y - from_y) * t;
                    self.send_cdp(
                        &mut ws,
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseMoved", "x": ix.round() as i32, "y": iy.round() as i32, "button": btn }),
                    )?;
                }
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseReleased", "x": to_x, "y": to_y, "button": btn, "clickCount": 1 }),
                )?;
                "cdp_drag_dispatched".to_string()
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseWheel",
                        "x": x,
                        "y": y,
                        "deltaX": delta_x,
                        "deltaY": delta_y
                    }),
                )?;
                "cdp_scroll_dispatched".to_string()
            }
            InputAction::TypeText { text, .. } => {
                self.send_cdp(&mut ws, "Input.insertText", json!({ "text": text }))?;
                "cdp_insert_text".to_string()
            }
            InputAction::PressKey { key, modifiers } => {
                let mods = cdp_modifier_bits(modifiers);
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "rawKeyDown", "key": key, "modifiers": mods }),
                )?;
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyUp", "key": key, "modifiers": mods }),
                )?;
                "cdp_press_key".to_string()
            }
            InputAction::KeyDown { key } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "rawKeyDown", "key": key }),
                )?;
                "cdp_key_down".to_string()
            }
            InputAction::KeyUp { key } => {
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyUp", "key": key }),
                )?;
                "cdp_key_up".to_string()
            }
            InputAction::InvokeElement {
                element_id,
                element_action,
            } => {
                let expr = build_cdp_element_js(element_id, element_action);
                let eval_res = self.send_cdp(
                    &mut ws,
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                )?;
                let ok = eval_res
                    .pointer("/result/value/ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !ok {
                    let msg = eval_res
                        .pointer("/result/value/error")
                        .and_then(Value::as_str)
                        .unwrap_or("element not found");
                    return Err(cdp_err(format!(
                        "CDP invoke_element '{element_id}' failed: {msg}"
                    )));
                }
                format!("cdp_invoke_element:{element_id}")
            }
        };

        let after_cursor = self.probe.physical_cursor_pos();
        let after_fg = self.probe.foreground_window();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::Cdp,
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

fn cdp_button(btn: MouseButton) -> &'static str {
    match btn {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn cdp_modifier_bits(mods: &[String]) -> u32 {
    let mut bits = 0u32;
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "alt" => bits |= 1,
            "ctrl" | "control" => bits |= 2,
            "meta" | "win" | "cmd" => bits |= 4,
            "shift" => bits |= 8,
            _ => {}
        }
    }
    bits
}

fn build_cdp_element_js(element_id: &str, action: &ElementAction) -> String {
    let selector_json = serde_json::to_string(element_id).unwrap_or_else(|_| "\"\"".into());
    let op_js = match action {
        ElementAction::Invoke | ElementAction::Toggle => "el.click(); return { ok: true };".into(),
        ElementAction::Select => "el.focus(); return { ok: true };".into(),
        ElementAction::Expand => {
            "el.setAttribute('aria-expanded','true'); el.click(); return { ok: true };".into()
        }
        ElementAction::Collapse => {
            "el.setAttribute('aria-expanded','false'); el.click(); return { ok: true };".into()
        }
        ElementAction::SetValue { value } => {
            let v = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
            format!(
                "el.value = {v}; el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); return {{ ok: true }};"
            )
        }
        ElementAction::Scroll {
            vertical,
            horizontal,
        } => {
            format!("el.scrollBy({horizontal}, {vertical}); return {{ ok: true }};")
        }
    };
    format!(
        "(() => {{ const sel = {selector_json}; const el = document.getElementById(sel) || document.querySelector(sel); if (!el) return {{ ok: false, error: 'not_found' }}; {op_js} }})()"
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpTargetInfo {
    #[serde(default)]
    title: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(default)]
    web_socket_debugger_url: Option<String>,
}

fn fetch_cdp_targets(host: &str, port: u16) -> Result<Vec<CdpTargetInfo>, CoreError> {
    let host = validate_loopback_host(host)?;
    let body = http_get_loopback(&host, port, "/json/list")?;
    serde_json::from_str(&body)
        .map_err(|e| cdp_err(format!("failed to parse CDP /json/list: {e}")))
}

fn select_target_ws_url(
    targets: &[CdpTargetInfo],
    window: &WindowInfo,
    title_filter: Option<&str>,
) -> Option<String> {
    let pages: Vec<&CdpTargetInfo> = targets
        .iter()
        .filter(|t| t.web_socket_debugger_url.is_some())
        .collect();
    if let Some(tf) = title_filter {
        let low = tf.to_ascii_lowercase();
        if let Some(hit) = pages
            .iter()
            .find(|t| t.title.to_ascii_lowercase().contains(&low))
        {
            return hit.web_socket_debugger_url.clone();
        }
    }
    let win_low = window.title.to_ascii_lowercase();
    if !win_low.is_empty() {
        if let Some(hit) = pages.iter().find(|t| {
            !t.title.is_empty()
                && (win_low.contains(&t.title.to_ascii_lowercase())
                    || t.title.to_ascii_lowercase().contains(&win_low))
        }) {
            return hit.web_socket_debugger_url.clone();
        }
    }
    pages
        .iter()
        .find(|t| t.target_type == "page")
        .or_else(|| pages.first())
        .and_then(|t| t.web_socket_debugger_url.clone())
}

pub(crate) fn connect_loopback(host: &str, port: u16) -> Result<TcpStream, CoreError> {
    let host = validate_loopback_host(host)?;
    let addr_str = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let addrs: Vec<SocketAddr> = addr_str
        .to_socket_addrs()
        .map_err(|e| cdp_err(format!("resolve {addr_str}: {e}")))?
        .filter(|a| a.ip().is_loopback())
        .collect();
    let addr = addrs.into_iter().next().ok_or_else(|| CoreError::PermissionDenied {
        agent_id: "system".into(),
        operation: "connect_loopback".into(),
        reason: format!("resolved address for '{host}' is not loopback"),
    })?;
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)
        .map_err(|e| cdp_err(format!("connect {addr}: {e}")))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    Ok(stream)
}

fn http_get_loopback(host: &str, port: u16, path: &str) -> Result<String, CoreError> {
    let mut stream = connect_loopback(host, port)?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| cdp_err(format!("HTTP GET write failed: {e}")))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| cdp_err(format!("HTTP GET read failed: {e}")))?;
    let text = String::from_utf8_lossy(&raw);
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| cdp_err("malformed HTTP response from CDP endpoint"))?;
    let status_line = headers.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") && !status_line.ends_with(" 200") {
        return Err(cdp_err(format!("CDP GET {path} returned '{status_line}'")));
    }
    if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        Ok(decode_chunked(body))
    } else {
        Ok(body.to_string())
    }
}

pub(crate) fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some((size_line, after_size)) = rest.split_once("\r\n") {
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if len == 0 || after_size.len() < len {
            break;
        }
        out.push_str(&after_size[..len]);
        rest = after_size[len..].strip_prefix("\r\n").unwrap_or("");
    }
    out
}

/// Minimal RFC 6455 loopback WebSocket client for CDP messaging.
struct WsClient {
    stream: TcpStream,
    mask_seed: u64,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self, CoreError> {
        let stripped = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| cdp_err(format!("unsupported WebSocket URL '{ws_url}' (expected ws://)")))?;
        let (authority, path) = match stripped.find('/') {
            Some(idx) => (&stripped[..idx], &stripped[idx..]),
            None => (stripped, "/"),
        };
        let (host, port) = parse_host_port(authority, 9222)?;
        let host = validate_loopback_host(&host)?;
        let mut stream = connect_loopback(&host, port)?;

        let nonce = EngineState::now_ms().to_le_bytes();
        let mut key_bytes = [0u8; 16];
        key_bytes[..8].copy_from_slice(&nonce);
        key_bytes[8..].copy_from_slice(&0x6372_756e_6368_6d73u64.to_le_bytes());
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);

        let handshake = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(handshake.as_bytes())
            .map_err(|e| cdp_err(format!("WS handshake write failed: {e}")))?;

        let mut header_buf = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !header_buf.ends_with(b"\r\n\r\n") {
            stream
                .read_exact(&mut byte)
                .map_err(|e| cdp_err(format!("WS handshake read failed: {e}")))?;
            header_buf.push(byte[0]);
            if header_buf.len() > 16384 {
                return Err(cdp_err("WS handshake response header too large"));
            }
        }
        let header_str = String::from_utf8_lossy(&header_buf);
        let first_line = header_str.lines().next().unwrap_or("");
        if !first_line.contains(" 101 ") && !first_line.ends_with(" 101") {
            return Err(cdp_err(format!("WS upgrade rejected: '{first_line}'")));
        }

        Ok(Self {
            stream,
            mask_seed: EngineState::now_ms().wrapping_add(0x9e37_79b9_7f4a_7c15),
        })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), CoreError> {
        self.mask_seed = self
            .mask_seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let mask = (self.mask_seed as u32).to_be_bytes();

        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| cdp_err(format!("WS send failed: {e}")))
    }

    fn send_text(&mut self, text: &str) -> Result<(), CoreError> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn read_text(&mut self) -> Result<String, CoreError> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| cdp_err(format!("WS frame header read failed: {e}")))?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = hdr[1] & 0x7f;
            let payload_len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut b = [0u8; 2];
                    self.stream
                        .read_exact(&mut b)
                        .map_err(|e| cdp_err(format!("WS 16-bit len read failed: {e}")))?;
                    usize::from(u16::from_be_bytes(b))
                }
                _ => {
                    let mut b = [0u8; 8];
                    self.stream
                        .read_exact(&mut b)
                        .map_err(|e| cdp_err(format!("WS 64-bit len read failed: {e}")))?;
                    u64::from_be_bytes(b) as usize
                }
            };
            if payload_len > 32 * 1024 * 1024 {
                return Err(cdp_err("WS frame exceeds 32 MiB safety limit"));
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream
                    .read_exact(&mut m)
                    .map_err(|e| cdp_err(format!("WS mask read failed: {e}")))?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            self.stream
                .read_exact(&mut payload)
                .map_err(|e| cdp_err(format!("WS payload read failed: {e}")))?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                0x9 => {
                    let _ = self.send_frame(0xA, &payload);
                }
                0xA => {}
                0x8 => {
                    return Err(cdp_err("CDP WebSocket closed by server"));
                }
                0x1 | 0x0 => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(assembled)
                            .map_err(|e| cdp_err(format!("CDP text frame was not UTF-8: {e}")));
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16), CoreError> {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once(']') {
            let port = if let Some(p) = tail.strip_prefix(':') {
                p.parse::<u16>()
                    .map_err(|_| cdp_err(format!("invalid port in '{authority}'")))?
            } else {
                default_port
            };
            return Ok((h.to_string(), port));
        }
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p
                .parse::<u16>()
                .map_err(|_| cdp_err(format!("invalid port in '{authority}'")))?;
            Ok((h.to_string(), port))
        }
        None => Ok((authority.to_string(), default_port)),
    }
}

fn parse_image_dimensions(bytes: &[u8], format: ImageFormat) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" => {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((w, h))
        }
        _ => None,
    }
}

fn build_ax_tree(
    nodes: &[Value],
    max_depth: usize,
    max_elements: usize,
) -> (UiElementNode, usize) {
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    for n in nodes {
        if let Some(id) = n.get("nodeId").and_then(Value::as_str) {
            by_id.insert(id.to_string(), n);
        }
    }
    let root_id = nodes
        .first()
        .and_then(|n| n.get("nodeId").and_then(Value::as_str))
        .unwrap_or("root");
    let mut count = 0usize;
    let tree = build_ax_node(root_id, &by_id, 0, max_depth, max_elements, &mut count, None);
    (tree, count)
}

fn build_ax_node(
    node_id: &str,
    by_id: &HashMap<String, &Value>,
    depth: usize,
    max_depth: usize,
    max_elements: usize,
    count: &mut usize,
    parent_id: Option<String>,
) -> UiElementNode {
    *count += 1;
    let Some(val) = by_id.get(node_id) else {
        return UiElementNode {
            element_id: format!("ax:{node_id}"),
            name: String::new(),
            control_type: "Unknown".into(),
            automation_id: node_id.into(),
            class_name: "AXNode".into(),
            bounding_rect: RectI32::new(0, 0, 0, 0),
            enabled: true,
            offscreen: false,
            value: None,
            toggle_state: None,
            supported_patterns: Vec::new(),
            parent_id,
            children: Vec::new(),
        };
    };

    let role = val
        .pointer("/role/value")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let name = val
        .pointer("/name/value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let value = val
        .pointer("/value/value")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let elem_id = format!("ax:{node_id}");

    let mut children = Vec::new();
    if depth < max_depth {
        if let Some(child_ids) = val.get("childIds").and_then(Value::as_array) {
            for cid in child_ids {
                if *count >= max_elements {
                    break;
                }
                if let Some(cid_str) = cid.as_str() {
                    children.push(build_ax_node(
                        cid_str,
                        by_id,
                        depth + 1,
                        max_depth,
                        max_elements,
                        count,
                        Some(elem_id.clone()),
                    ));
                }
            }
        }
    }

    UiElementNode {
        element_id: elem_id,
        name,
        control_type: role,
        automation_id: node_id.to_string(),
        class_name: "AXNode".into(),
        bounding_rect: RectI32::new(0, 0, 0, 0),
        enabled: true,
        offscreen: false,
        value,
        toggle_state: None,
        supported_patterns: vec!["CdpInvoke".into()],
        parent_id,
        children,
    }
}

fn build_dom_tree(
    val: &Value,
    depth: usize,
    max_depth: usize,
    max_elements: usize,
    count: &mut usize,
    parent_id: Option<String>,
) -> UiElementNode {
    *count += 1;
    let node_id = val
        .get("nodeId")
        .and_then(Value::as_i64)
        .map(|i| i.to_string())
        .unwrap_or_else(|| "0".into());
    let tag = val
        .get("nodeName")
        .and_then(Value::as_str)
        .unwrap_or("DOMNode")
        .to_string();
    let value = val
        .get("nodeValue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let elem_id = format!("dom:{node_id}");

    let mut children = Vec::new();
    if depth < max_depth {
        if let Some(arr) = val.get("children").and_then(Value::as_array) {
            for child in arr {
                if *count >= max_elements {
                    break;
                }
                children.push(build_dom_tree(
                    child,
                    depth + 1,
                    max_depth,
                    max_elements,
                    count,
                    Some(elem_id.clone()),
                ));
            }
        }
    }

    UiElementNode {
        element_id: elem_id,
        name: tag.clone(),
        control_type: tag,
        automation_id: node_id,
        class_name: "DOMNode".into(),
        bounding_rect: RectI32::new(0, 0, 0, 0),
        enabled: true,
        offscreen: false,
        value,
        toggle_state: None,
        supported_patterns: vec!["CdpInvoke".into()],
        parent_id,
        children,
    }
}
