use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CaptureResult, CaptureStatus, CoreError,
    ElementAction, EngineState, ExecutionOutcome, FieldProtection, ImageFormat, InputAction,
    InputBackend, MouseButton, RectI32, SideEffectReport, SizeU32, SnapshotMeta, UiElementNode,
    UiTreeSnapshot, VerificationStatus, WindowId, WindowInfo,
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

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(3);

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
    bindings: Arc<Mutex<HashMap<WindowId, (String, String)>>>,
    idle: Arc<Mutex<HashMap<WindowId, (Instant, WsClient)>>>,
    viewports: Arc<Mutex<HashMap<WindowId, Viewport>>>,
    nodes: Arc<Mutex<HashMap<WindowId, HashSet<u64>>>>,
    frames: Arc<crate::FrameCache>,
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
            bindings: Arc::new(Mutex::new(HashMap::new())),
            idle: Arc::new(Mutex::new(HashMap::new())),
            viewports: Arc::new(Mutex::new(HashMap::new())),
            nodes: Arc::new(Mutex::new(HashMap::new())),
            frames: Arc::new(crate::FrameCache::default()),
            next_id: Arc::new(AtomicU64::new(0)),
            probe,
        }
    }

    pub fn register_endpoint(&self, cfg: CdpEndpointConfig) -> Result<CdpEndpointConfig, CoreError> {
        let cfg = cfg.normalized()?;
        let mut guard = self.endpoints.write().unwrap();
        if self
            .bindings
            .lock()
            .unwrap()
            .values()
            .any(|(id, _)| id == &cfg.endpoint_id)
            && !guard.iter().any(|e| e == &cfg)
        {
            return Err(CoreError::TargetMismatch);
        }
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
        self.resolve_endpoint(window).ok().flatten()
    }

    pub fn resolve_endpoint(
        &self,
        window: &WindowInfo,
    ) -> Result<Option<CdpEndpointConfig>, CoreError> {
        let endpoints = self.endpoints.read().unwrap();
        let mut candidates = endpoints.iter().filter(|e| e.matches_window(window));
        let result = candidates.next().cloned();
        if candidates.next().is_some()
            || self
                .bindings
                .lock()
                .unwrap()
                .get(&window.window_id)
                .is_some_and(|(id, _)| result.as_ref().map(|ep| &ep.endpoint_id) != Some(id))
        {
            return Err(CoreError::TargetMismatch);
        }
        Ok(result)
    }

    pub fn forget_window(&self, id: WindowId) {
        self.idle.lock().unwrap().remove(&id);
        self.viewports.lock().unwrap().remove(&id);
        self.nodes.lock().unwrap().remove(&id);
        self.frames.invalidate(id);
        self.bindings.lock().unwrap().remove(&id);
    }

    /// A stop must never redirect releases to a different page or a native input backend.
    pub(crate) fn release_held(
        &self,
        window: &WindowInfo,
        release: &crunch_mouse_core::HeldInputRelease,
    ) {
        let id = window.window_id;
        let Some((_, pinned)) = self.bindings.lock().unwrap().get(&id).cloned() else {
            return;
        };
        let idle = self.idle.lock().unwrap().remove(&id);
        let mut ws = match idle {
            Some((_, ws)) if ws.url == pinned => ws,
            _ => match self.connect_for_window(window) {
                Ok(ws) if ws.url == pinned => ws,
                _ => return,
            },
        };
        let x = release.position.x.saturating_sub(window.client_rect.left);
        let y = release.position.y.saturating_sub(window.client_rect.top);
        let viewport = self.viewports.lock().unwrap().get(&id).copied();
        let point = viewport.map_or(Ok((f64::from(x), f64::from(y))), |v| {
            v.map_point(window, x, y)
        });
        if let Ok((x, y)) = point {
            for &button in release.pressed_buttons.iter().rev() {
                let _ = self.send_cdp(&mut ws, "Input.dispatchMouseEvent", json!({
                    "type": "mouseReleased", "x": x, "y": y, "button": cdp_button(button), "clickCount": 1
                }));
            }
        }
        for key in release.held_keys.iter().rev() {
            let _ = self.send_cdp(
                &mut ws,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key }),
            );
        }
    }

    fn next_msg_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn connect_for_window(&self, window: &WindowInfo) -> Result<WsClient, CoreError> {
        let ep = self
            .resolve_endpoint(window)?
            .ok_or_else(|| CoreError::NoCompatibleBackend {
                reason: format!("no CDP endpoint registered for '{}'", window.app_name),
            })?;
        let idle = self.idle.lock().unwrap().remove(&window.window_id);
        if let Some((since, mut ws)) = idle {
            if since.elapsed() < Duration::from_secs(5) {
                // Only discovery is retried. Never reconnect and replay a command after writing it.
                if let Ok(result) = self.send_cdp(&mut ws, "Target.getTargets", json!({})) {
                    if let Some(infos) = result.get("targetInfos").and_then(Value::as_array) {
                        let targets = infos
                            .iter()
                            .map(|info| CdpTargetInfo {
                                title: info["title"].as_str().unwrap_or_default().into(),
                                target_type: info["type"].as_str().unwrap_or_default().into(),
                                web_socket_debugger_url: info["targetId"]
                                    .as_str()
                                    .map(str::to_owned),
                            })
                            .collect::<Vec<_>>();
                        let selected =
                            select_target_ws_url(&targets, window, ep.title_filter.as_deref())
                                .ok_or(CoreError::TargetMismatch)?;
                        if Some(selected.as_str()) != ws.url.rsplit('/').next() {
                            return Err(CoreError::TargetMismatch);
                        }
                        return Ok(ws);
                    }
                }
            }
        }
        let targets = fetch_cdp_targets(&ep.host, ep.port)?;
        let ws_url = select_target_ws_url(&targets, window, ep.title_filter.as_deref())
            .ok_or(CoreError::TargetMismatch)?;
        let authority = ws_url
            .strip_prefix("ws://")
            .and_then(|s| s.split_once('/'))
            .map(|(host, _)| host)
            .ok_or(CoreError::TargetMismatch)?;
        let (host, port) = parse_host_port(authority, 9222)?;
        if validate_loopback_host(&host).is_err()
            || port != ep.port
            || ws_url.contains(['\r', '\n'])
        {
            return Err(CoreError::TargetMismatch);
        }
        {
            let mut pins = self.bindings.lock().unwrap();
            if pins.iter().any(|(id, (bound, url))| {
                if *id == window.window_id {
                    bound != &ep.endpoint_id || url != &ws_url
                } else {
                    url == &ws_url
                }
            }) {
                return Err(CoreError::TargetMismatch);
            }
            pins.insert(window.window_id, (ep.endpoint_id, ws_url.clone()));
        }
        WsClient::connect(&ws_url)
    }

    fn recycle(&self, window: &WindowInfo, ws: WsClient) {
        let mut idle = self.idle.lock().unwrap();
        idle.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(5));
        if idle.len() >= 8 {
            if let Some(old) = idle
                .iter()
                .min_by_key(|(_, (since, _))| since)
                .map(|(id, _)| *id)
            {
                idle.remove(&old);
            }
        }
        idle.insert(window.window_id, (Instant::now(), ws));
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
            let mut val: Value = serde_json::from_str(&txt)
                .map_err(|e| cdp_err(format!("invalid CDP JSON response: {e}")))?;
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if val.get("error").is_some() {
                    return Err(cdp_err(format!("CDP error on '{method}'")));
                }
                return val
                    .get_mut("result")
                    .filter(|r| r.is_object())
                    .map(Value::take)
                    .ok_or_else(|| {
                        cdp_err("Missing CDP response. / CDP の応答を確認できません。")
                    });
            }
        }
        Err(cdp_err(format!(
            "timed out waiting for CDP response to '{method}'"
        )))
    }

    pub(crate) fn has_viewport(&self, id: WindowId) -> bool {
        self.viewports.lock().unwrap().contains_key(&id)
    }

    /// Observe the same pinned page without issuing a public snapshot or replacing its base.
    pub(crate) fn verification_pixels(
        &self,
        win: &WindowInfo,
        roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let capture = match roi {
            Some(rect) => crate::client_bounds(win, rect)?,
            None => win.client_rect,
        };
        let mut ws = self.connect_for_window(win).ok()?;
        let view = Viewport::parse(
            &self
                .send_cdp(&mut ws, "Page.getLayoutMetrics", json!({}))
                .ok()?,
        )?;
        if self
            .viewports
            .lock()
            .unwrap()
            .get(&win.window_id)
            .is_some_and(|v| *v != view)
        {
            return None;
        }
        let clip = view.clip(win, capture, Some(1024), Some(1024))?;
        let data = self
            .send_cdp(
                &mut ws,
                "Page.captureScreenshot",
                json!({"format":"png", "captureBeyondViewport":false, "clip":clip}),
            )
            .ok()?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data["data"].as_str()?)
            .ok()?;
        let image = crate::image_ops::decode_png_to_rgba(&bytes).ok()?;
        self.viewports.lock().unwrap().insert(win.window_id, view);
        self.recycle(win, ws);
        Some((image.width, image.height, image.data))
    }

    pub(crate) fn capture_for_delivery(
        &self,
        win: &WindowInfo,
        target: &crunch_mouse_core::CaptureTarget,
        options: &crate::CaptureOptions,
        request: &crate::FrameRequest,
    ) -> Result<CaptureResult, CoreError> {
        let rect = match target {
            crunch_mouse_core::CaptureTarget::SubRect { rect } => Some(*rect),
            _ => options.crop_rect,
        };
        let capture = match rect {
            Some(r) => crate::client_bounds(win, r).ok_or(CoreError::TargetMismatch)?,
            None => win.client_rect,
        };
        let mut ws = self.connect_for_window(win)?;
        let metrics = self.send_cdp(&mut ws, "Page.getLayoutMetrics", json!({}))?;
        let view = Viewport::parse(&metrics).ok_or(CoreError::TargetMismatch)?;
        if capture.is_empty() || win.client_rect.is_empty() {
            return Err(CoreError::TargetMismatch);
        }
        if request.requires_redaction() {
            request.publish_secure_fields(self.secure_fields_via_dom(&mut ws, win, view));
        }
        let direct_jpeg = request.direct_encoded_image(options)
            && options.format == ImageFormat::Jpeg
            && request.record_direct_release(capture);
        let mut params = if direct_jpeg {
            json!({"format":"jpeg", "quality":options.quality.clamp(10, 100), "captureBeyondViewport":false})
        } else {
            json!({"format":"png","captureBeyondViewport":false})
        };
        // Unclipped screenshots can include browser scrollbars. Match the CSS
        // viewport used by map_point even when no resize or crop was requested.
        params["clip"] = view
            .clip(win, capture, options.max_width, options.max_height)
            .ok_or(CoreError::TargetMismatch)?;
        let res = self.send_cdp(&mut ws, "Page.captureScreenshot", params)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(res["data"].as_str().ok_or(CoreError::TargetMismatch)?)
            .map_err(|_| CoreError::TargetMismatch)?;
        if direct_jpeg {
            let (w, h) = parse_image_dimensions(&bytes, ImageFormat::Jpeg)
                .filter(|(w, h)| *w > 0 && *h > 0 && bytes.ends_with(&[0xff, 0xd9]))
                .ok_or(CoreError::TargetMismatch)?;
            self.frames.invalidate(win.window_id);
            self.viewports.lock().unwrap().insert(win.window_id, view);
            self.recycle(win, ws);
            return Ok(CaptureResult {
                status: CaptureStatus::Captured {
                    method: "cdp_page_capture".into(),
                },
                meta: Some(SnapshotMeta {
                    snapshot_id: String::new(),
                    window_id: win.window_id,
                    window_rect: win.window_rect,
                    client_rect: win.client_rect,
                    capture_rect: capture,
                    image_size: SizeU32::new(w, h),
                    dpi: win.dpi,
                    generation: 0,
                    captured_at_ms: EngineState::now_ms(),
                }),
                pixel_digest: Some(fnv1a_64(&bytes)),
                png_bytes: bytes,
                mime_type: options.format.mime_type().into(),
                diff: None,
                redaction: None,
            });
        }
        let image = crate::image_ops::decode_png_to_rgba(&bytes).map_err(cdp_err)?;
        if self
            .viewports
            .lock()
            .unwrap()
            .insert(win.window_id, view)
            .is_some_and(|old| old != view)
        {
            self.frames.invalidate(win.window_id);
        }
        self.recycle(win, ws);
        Ok(self.frames.render_with_png(
            request,
            image,
            "cdp_page_capture".into(),
            win.window_id,
            win.window_rect,
            win.client_rect,
            capture,
            win.dpi,
            options,
            Some(bytes),
        ))
    }

    /// Captures a window via CDP `Page.captureScreenshot` without stealing focus (FR-009 / Phase 4).
    pub fn capture_screenshot(
        &self,
        window: &WindowInfo,
        format: ImageFormat,
        quality: u8,
    ) -> Result<CaptureResult, CoreError> {
        let mut ws = self.connect_for_window(window)?;
        let viewport = self
            .send_cdp(&mut ws, "Page.getLayoutMetrics", json!({}))
            .ok()
            .as_ref()
            .and_then(Viewport::parse);
        let mut params = match format {
            ImageFormat::Png => json!({ "format": "png" }),
            ImageFormat::Jpeg => json!({ "format": "jpeg", "quality": quality.clamp(10, 100) }),
        };
        if let Some(view) = viewport {
            params["captureBeyondViewport"] = json!(false);
            params["clip"] = view
                .clip(window, window.client_rect, None, None)
                .ok_or(CoreError::TargetMismatch)?;
        }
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
        let (img_w, img_h) = parse_image_dimensions(&bytes, format)
            .filter(|(w, h)| *w > 0 && *h > 0)
            .ok_or_else(|| cdp_err("Invalid CDP dimensions / CDP の画像サイズが不正です"))?;
        if let Some(view) = viewport {
            self.viewports
                .lock()
                .unwrap()
                .insert(window.window_id, view);
        } else {
            self.viewports.lock().unwrap().remove(&window.window_id);
        }
        self.recycle(window, ws);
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
            redaction: None,
        })
    }

    /// Lists password inputs (and `-webkit-text-security` fields) of the pinned page in desktop
    /// coordinates. Same-origin frames and open shadow roots are searched; frames whose
    /// document cannot be read are returned whole, so their pixels are masked too.
    fn secure_fields_via_dom(
        &self,
        ws: &mut WsClient,
        win: &WindowInfo,
        view: Viewport,
    ) -> crate::redaction::SecureFieldScan {
        use crate::redaction::SecureFieldScan;
        let res = match self.send_cdp(
            ws,
            "Runtime.evaluate",
            json!({"expression": SECURE_FIELD_JS, "returnByValue": true, "silent": true}),
        ) {
            Ok(res) => res,
            Err(_) => return SecureFieldScan::failed("page did not answer"),
        };
        if res.get("exceptionDetails").is_some() {
            return SecureFieldScan::failed("page script failed");
        }
        let Some(rects) = res["result"]["value"]["rects"].as_array() else {
            return SecureFieldScan::failed("unexpected page answer");
        };
        let mut regions = Vec::with_capacity(rects.len());
        for rect in rects {
            let edge = |i: usize| rect.get(i).and_then(Value::as_f64).filter(|v| v.is_finite());
            let (Some(l), Some(t), Some(r), Some(b)) = (edge(0), edge(1), edge(2), edge(3)) else {
                return SecureFieldScan::failed("unexpected page answer");
            };
            match view.css_rect_to_desktop(win, l, t, r, b) {
                Some(region) => regions.push(region),
                None => return SecureFieldScan::failed("unmappable field bounds"),
            }
        }
        SecureFieldScan::Complete {
            source: "cdp_dom_password",
            regions,
        }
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

        // Layout is optional. Never infer visibility from an AX role or an enabled flag.
        let mut ignored = HashSet::new();
        let (mut root, count, frame, complete) = match self.send_cdp(
            &mut ws,
            "Accessibility.getFullAXTree",
            json!({ "depth": max_depth }),
        ) {
            Ok(val) if val.get("nodes").and_then(Value::as_array).is_some() => {
                let ax = val["nodes"].as_array().unwrap();
                let frame = ax.first().and_then(|n| n["frameId"].as_str());
                for n in ax {
                    if n["ignored"] == true
                        || n["frameId"].as_str().is_some_and(|id| Some(id) != frame)
                        || n["properties"].as_array().is_some_and(|props| {
                            props
                                .iter()
                                .any(|p| p["name"] == "hidden" && p["value"]["value"] == true)
                        })
                    {
                        if let Some(id) = n["backendDOMNodeId"].as_u64() {
                            ignored.insert(id);
                        }
                    }
                }
                let (tree, count, complete) = build_ax_tree(ax, max_depth, max_elements);
                (tree, count, frame.map(str::to_owned), complete)
            }
            _ => {
                let dom = self.send_cdp(
                    &mut ws,
                    "DOM.getDocument",
                    json!({ "depth": max_depth as i64 }),
                )?;
                let root_node = &dom["root"];
                let mut count = 0usize;
                let tree = build_dom_tree(root_node, 0, max_depth, max_elements, &mut count, None);
                (
                    tree,
                    count,
                    root_node["frameId"].as_str().map(str::to_owned),
                    false,
                )
            }
        };

        let mut nodes = HashSet::new();
        let mut pending = vec![&root];
        while let Some(node) = pending.pop() {
            if let Some(id) = node
                .element_id
                .strip_prefix("cdp:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                nodes.insert(id);
            }
            pending.extend(&node.children);
        }
        if !nodes.is_empty() && !window.client_rect.is_empty() && !window.minimized {
            // Never log or cache the DOM snapshot: it can include form data.
            if let Ok((snapshot, metrics)) = self.tree_geometry(&mut ws) {
                if let Some(layout) = TreeLayout::parse(
                    &snapshot,
                    &metrics,
                    window.client_rect,
                    frame.as_deref(),
                    &root,
                ) {
                    layout.apply(&mut root, &ignored);
                }
            }
        }
        self.nodes.lock().unwrap().insert(window.window_id, nodes);
        self.recycle(window, ws);
        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
            complete,
        })
    }

    /// Pure read-only UI tree read for `wait_until` bounded by an absolute `deadline`.
    ///
    /// Opens a dedicated ephemeral WebSocket connection with local message IDs (`1..`) and
    /// never mutates shared `idle`, `bindings`, `nodes`, `viewports`, or `frames`.
    pub fn read_ui_tree_readonly(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_elements: usize,
        deadline: Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        if Instant::now() >= deadline {
            return Err(cdp_err("timed out before CDP read"));
        }
        let ep = self
            .resolve_endpoint(window)?
            .ok_or_else(|| CoreError::NoCompatibleBackend {
                reason: format!("no CDP endpoint registered for '{}'", window.app_name),
            })?;
        let targets = fetch_cdp_targets_with_deadline(&ep.host, ep.port, deadline)?;
        let ws_url = select_target_ws_url(&targets, window, ep.title_filter.as_deref())
            .ok_or(CoreError::TargetMismatch)?;
        let authority = ws_url
            .strip_prefix("ws://")
            .and_then(|s| s.split_once('/'))
            .map(|(host, _)| host)
            .ok_or(CoreError::TargetMismatch)?;
        let (host, port) = parse_host_port(authority, 9222)?;
        if validate_loopback_host(&host).is_err()
            || port != ep.port
            || ws_url.contains(['\r', '\n'])
        {
            return Err(CoreError::TargetMismatch);
        }
        // Validate existing bindings read-only without inserting or modifying shared state.
        {
            let pins = self.bindings.lock().unwrap();
            if pins.iter().any(|(id, (bound, url))| {
                if *id == window.window_id {
                    bound != &ep.endpoint_id || url != &ws_url
                } else {
                    url == &ws_url
                }
            }) {
                return Err(CoreError::TargetMismatch);
            }
        }
        let mut ws = WsClient::connect_until(&ws_url, deadline)?;
        let max_depth = max_depth.clamp(1, 32);
        let max_elements = max_elements.clamp(1, 2000);
        let mut local_msg_id = 0u64;

        let (root, count, complete) = match send_cdp_with_deadline(
            &mut ws,
            &mut local_msg_id,
            "Accessibility.getFullAXTree",
            json!({ "depth": max_depth }),
            deadline,
        ) {
            Ok(val) if val.get("nodes").and_then(Value::as_array).is_some() => {
                let ax = val["nodes"].as_array().unwrap();
                build_ax_tree(ax, max_depth, max_elements)
            }
            _ => {
                if Instant::now() >= deadline {
                    return Err(cdp_err("timed out during CDP AX tree read"));
                }
                let dom = send_cdp_with_deadline(
                    &mut ws,
                    &mut local_msg_id,
                    "DOM.getDocument",
                    json!({ "depth": max_depth as i64 }),
                    deadline,
                )?;
                let root_node = &dom["root"];
                let mut count = 0usize;
                let tree = build_dom_tree(root_node, 0, max_depth, max_elements, &mut count, None);
                (tree, count, false)
            }
        };

        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
            complete,
        })
    }

    fn tree_geometry(&self, ws: &mut WsClient) -> Result<(Value, Value), CoreError> {
        let snapshot = self.send_cdp(
            ws,
            "DOMSnapshot.captureSnapshot",
            json!({"computedStyles": TREE_STYLES}),
        )?;
        let metrics = self.send_cdp(ws, "Page.getLayoutMetrics", json!({}))?;
        Ok((snapshot, metrics))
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
        self.execute_checked(window, action, &|| Ok(()))
    }

    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &crunch_mouse_core::DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        let start = Instant::now();
        let before_fg = self.probe.foreground_window();

        let mut ws = self.connect_for_window(window)?;
        let mut viewport = self
            .viewports
            .lock()
            .unwrap()
            .get(&window.window_id)
            .copied();
        if viewport.is_some()
            || matches!(
                action,
                InputAction::Move { .. }
                    | InputAction::Click { .. }
                    | InputAction::DoubleClick { .. }
                    | InputAction::Drag { .. }
                    | InputAction::MouseDown { .. }
                    | InputAction::MouseUp { .. }
                    | InputAction::Scroll { .. }
            )
        {
            check()?;
            let metrics = self.send_cdp(&mut ws, "Page.getLayoutMetrics", json!({}))?;
            let current = Viewport::parse(&metrics);
            if viewport.is_some() && current != viewport {
                return Err(CoreError::TargetMismatch);
            }
            viewport = current;
            if let Some(view) = current {
                self.viewports
                    .lock()
                    .unwrap()
                    .insert(window.window_id, view);
            } else if window.dpi != 96 {
                return Err(CoreError::TargetMismatch);
            }
        }
        let mouse = |ws: &mut WsClient, event: &str, x: i32, y: i32, extra: Value| {
            if event != "mouseReleased" {
                check()?;
            }
            let (x, y) = match viewport {
                Some(view) => view.map_point(window, x, y)?,
                None => (f64::from(x), f64::from(y)),
            };
            let mut params = extra;
            params["type"] = json!(event);
            params["x"] = json!(x);
            params["y"] = json!(y);
            self.send_cdp(ws, "Input.dispatchMouseEvent", params)
                .map(|_| ())
        };
        check()?;
        match action {
            InputAction::Move { x, y } => mouse(&mut ws, "mouseMoved", *x, *y, json!({}))?,
            InputAction::Click { x, y, button } | InputAction::DoubleClick { x, y, button } => {
                mouse(&mut ws, "mouseMoved", *x, *y, json!({}))?;
                let count = if matches!(action, InputAction::DoubleClick { .. }) {
                    2
                } else {
                    1
                };
                for click in 1..=count {
                    let params = json!({ "button": cdp_button(*button), "clickCount": click });
                    mouse(&mut ws, "mousePressed", *x, *y, params.clone())?;
                    mouse(&mut ws, "mouseReleased", *x, *y, params)?;
                }
            }
            InputAction::MouseDown { x, y, button } | InputAction::MouseUp { x, y, button } => {
                let event = if matches!(action, InputAction::MouseDown { .. }) {
                    "mousePressed"
                } else {
                    "mouseReleased"
                };
                mouse(
                    &mut ws,
                    event,
                    *x,
                    *y,
                    json!({ "button": cdp_button(*button), "clickCount": 1 }),
                )?;
            }
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
            } => {
                let n = (*steps).clamp(1, 32);
                let params = json!({ "button": cdp_button(*button), "clickCount": 1 });
                mouse(&mut ws, "mouseMoved", *from_x, *from_y, json!({}))?;
                mouse(&mut ws, "mousePressed", *from_x, *from_y, params.clone())?;
                let mut last = (*from_x, *from_y);
                let motion = (1..=n).try_for_each(|step| {
                    let t = f64::from(step) / f64::from(n);
                    let interpolate = |a: i32, b: i32| {
                        (f64::from(a) * (1.0 - t) + f64::from(b) * t).round() as i32
                    };
                    let x = interpolate(*from_x, *to_x);
                    let y = interpolate(*from_y, *to_y);
                    mouse(
                        &mut ws,
                        "mouseMoved",
                        x,
                        y,
                        json!({ "button": cdp_button(*button) }),
                    )?;
                    last = (x, y);
                    Ok(())
                });
                motion.and(mouse(&mut ws, "mouseReleased", last.0, last.1, params))?;
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                mouse(
                    &mut ws,
                    "mouseWheel",
                    *x,
                    *y,
                    json!({ "deltaX": delta_x, "deltaY": delta_y }),
                )?;
            }
            InputAction::TypeText { text, .. } => {
                self.send_cdp(&mut ws, "Input.insertText", json!({ "text": text }))?;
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
            }
            InputAction::KeyDown { key } | InputAction::KeyUp { key } => {
                let event = if matches!(action, InputAction::KeyDown { .. }) {
                    "rawKeyDown"
                } else {
                    "keyUp"
                };
                self.send_cdp(
                    &mut ws,
                    "Input.dispatchKeyEvent",
                    json!({ "type": event, "key": key }),
                )?;
            }
            InputAction::InvokeElement {
                element_id,
                element_action,
            } => {
                let eval_res = if let Some(id) = element_id.strip_prefix("cdp:") {
                    let node = id
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or(CoreError::TargetMismatch)?;
                    if !self
                        .nodes
                        .lock()
                        .unwrap()
                        .get(&window.window_id)
                        .is_some_and(|ids| ids.contains(&node))
                    {
                        return Err(CoreError::TargetMismatch);
                    }
                    let obj =
                        self.send_cdp(&mut ws, "DOM.resolveNode", json!({"backendNodeId":node}))?;
                    let object_id = obj
                        .pointer("/object/objectId")
                        .and_then(Value::as_str)
                        .ok_or(CoreError::TargetMismatch)?;
                    let function = format!(
                        "function() {{ const el = this; {} }}",
                        element_operation_js(element_action)
                    );
                    check()?;
                    let result = self.send_cdp(&mut ws, "Runtime.callFunctionOn",
                        json!({"objectId":object_id, "functionDeclaration":function, "returnByValue":true}))?;
                    let _ = self.send_cdp(
                        &mut ws,
                        "Runtime.releaseObject",
                        json!({"objectId":object_id}),
                    );
                    result
                } else {
                    if element_id.starts_with("ax:") || element_id.starts_with("dom:") {
                        return Err(CoreError::TargetMismatch);
                    }
                    let expr = build_cdp_element_js(element_id, element_action);
                    check()?;
                    self.send_cdp(
                        &mut ws,
                        "Runtime.evaluate",
                        json!({"expression":expr, "returnByValue":true}),
                    )?
                };
                if eval_res.get("exceptionDetails").is_some()
                    || eval_res
                        .pointer("/result/value/ok")
                        .and_then(Value::as_bool)
                        != Some(true)
                {
                    return Err(cdp_err(
                        "No positive CDP receipt / CDP の操作応答を確認できません",
                    ));
                }
            }
        }
        self.recycle(window, ws);
        let after_fg = self.probe.foreground_window();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::Cdp,
            dispatched: true,
            verification: VerificationStatus::Unverified {
                reason: "CDP accepted input. Result not checked. / CDP が入力を受け付けました。結果は未確認です。".into(),
            },
            side_effects: SideEffectReport {
                // Non-interfering CDP WebSocket dispatch never moves the physical OS cursor;
                // concurrent human mouse movement must not be misattributed to the AI.
                moved_physical_cursor: false,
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

pub(crate) fn cdp_button(btn: MouseButton) -> &'static str {
    match btn {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

pub(crate) fn cdp_modifier_bits(mods: &[String]) -> u32 {
    let mut bits = 0u32;
    for m in mods {
        match m.trim().to_ascii_lowercase().as_str() {
            "alt" | "menu" | "option" => bits |= 1,
            "ctrl" | "control" => bits |= 2,
            "meta" | "win" | "cmd" | "command" | "super" => bits |= 4,
            "shift" => bits |= 8,
            _ => {}
        }
    }
    bits
}

fn element_operation_js(action: &ElementAction) -> String {
    let operation = match action {
        ElementAction::Invoke => "el.click();".into(),
        ElementAction::Toggle => "if (!el.matches('input[type=checkbox], [role=checkbox], [role=switch]')) return {ok:false}; el.click();".into(),
        ElementAction::Select => "if (el.tagName !== 'OPTION') return {ok:false}; el.selected=true; el.closest('select')?.dispatchEvent(new Event('change',{bubbles:true}));".into(),
        ElementAction::Expand | ElementAction::Collapse => {
            let state = matches!(action, ElementAction::Expand);
            format!("if (!el.hasAttribute('aria-expanded')) return {{ok:false}}; if (el.getAttribute('aria-expanded') !== '{state}') el.click();")
        }
        ElementAction::SetValue { value } => {
            let v = serde_json::to_string(value).unwrap_or_default();
            format!("if (el.readOnly || !('value' in el)) return {{ok:false}}; el.value={v}; el.dispatchEvent(new Event('input',{{bubbles:true}})); el.dispatchEvent(new Event('change',{{bubbles:true}}));")
        }
        ElementAction::Scroll { vertical, horizontal } => format!("el.scrollBy({horizontal}, {vertical});"),
    };
    format!("if (!el || !el.isConnected || el.disabled || el.matches?.(\":disabled\") || el.getAttribute?.(\"aria-disabled\") === \"true\") return {{ok:false}}; {operation} return {{ok:true}};")
}

fn build_cdp_element_js(element_id: &str, action: &ElementAction) -> String {
    let selector = serde_json::to_string(element_id).unwrap_or_default();
    let operation = element_operation_js(action);
    format!("(() => {{ const s={selector}; const matches=document.querySelectorAll(document.getElementById(s) ? '#' + CSS.escape(s) : s); if (matches.length !== 1) return {{ok:false}}; const el=matches[0]; {operation} }})()")
}

/// Read-only page script. Returns visual-viewport CSS rectangles `[l, t, r, b]` of secure text
/// inputs plus every frame whose document is not readable (masked as a whole). It never reads
/// a field value.
const SECURE_FIELD_JS: &str = r#"(() => {
  const out = [];
  const vv = window.visualViewport;
  const secure = (el) => {
    if (el.tagName === 'INPUT' && String(el.type).toLowerCase() === 'password') return true;
    if (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA') return false;
    const s = getComputedStyle(el);
    const t = s.webkitTextSecurity || s.getPropertyValue('-webkit-text-security');
    return !!t && t !== 'none';
  };
  const add = (r, ox, oy) => {
    if (r.width > 0 && r.height > 0) out.push([r.left + ox, r.top + oy, r.right + ox, r.bottom + oy]);
  };
  const walk = (root, ox, oy, depth) => {
    if (depth > 16) throw new Error('nesting');
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) walk(el.shadowRoot, ox, oy, depth + 1);
      if (secure(el)) { for (const r of el.getClientRects()) add(r, ox, oy); continue; }
      if (el.tagName !== 'IFRAME' && el.tagName !== 'FRAME') continue;
      const box = el.getBoundingClientRect();
      let doc = null;
      try { doc = el.contentDocument; } catch (_) { doc = null; }
      if (doc && doc.documentElement) {
        const cs = getComputedStyle(el);
        walk(doc, ox + box.left + el.clientLeft + (parseFloat(cs.paddingLeft) || 0),
          oy + box.top + el.clientTop + (parseFloat(cs.paddingTop) || 0), depth + 1);
      } else {
        add(box, ox, oy);
      }
    }
  };
  walk(document, vv ? -vv.offsetLeft : 0, vv ? -vv.offsetTop : 0, 0);
  return { rects: out };
})()"#;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Viewport {
    width: f64,
    height: f64,
    scroll_x: f64,
    scroll_y: f64,
    scale: f64,
    zoom: f64,
}

impl Viewport {
    fn parse(metrics: &Value) -> Option<Self> {
        let css = metrics
            .get("cssVisualViewport")
            .or_else(|| metrics.get("cssLayoutViewport"))?;
        let width = css["clientWidth"].as_f64()?;
        let height = css["clientHeight"].as_f64()?;
        let scale = css["scale"].as_f64().unwrap_or(1.0);
        let zoom = css["zoom"].as_f64().unwrap_or(1.0);
        if [width, height, scale, zoom]
            .iter()
            .any(|x| !x.is_finite() || *x <= 0.0)
        {
            return None;
        }
        Some(Self {
            width,
            height,
            scale,
            zoom,
            scroll_x: css["pageX"].as_f64().unwrap_or_default(),
            scroll_y: css["pageY"].as_f64().unwrap_or_default(),
        })
    }

    fn clip(
        self,
        window: &WindowInfo,
        capture: RectI32,
        max_w: Option<u32>,
        max_h: Option<u32>,
    ) -> Option<Value> {
        let rect = window.client_rect;
        if rect.is_empty() || capture.is_empty() || rect.intersect(&capture) != Some(capture) {
            return None;
        }
        let sx = self.width / f64::from(rect.width());
        let sy = self.height / f64::from(rect.height());
        let width = f64::from(capture.width()) * sx;
        let height = f64::from(capture.height()) * sy;
        let scale = (f64::from(max_w.unwrap_or(u32::MAX)) / width)
            .min(f64::from(max_h.unwrap_or(u32::MAX)) / height)
            .min(1.0);
        if scale <= 0.0 {
            return None;
        }
        Some(json!({
            "x": self.scroll_x + f64::from(capture.left.checked_sub(rect.left)?) * sx,
            "y": self.scroll_y + f64::from(capture.top.checked_sub(rect.top)?) * sy,
            "width":width, "height":height, "scale":scale,
        }))
    }

    /// Visual-viewport CSS rectangle to desktop pixels, rounded outward.
    fn css_rect_to_desktop(
        self,
        window: &WindowInfo,
        left: f64,
        top: f64,
        right: f64,
        bottom: f64,
    ) -> Option<RectI32> {
        let client = window.client_rect;
        if client.is_empty() {
            return None;
        }
        let sx = f64::from(client.width()) / self.width;
        let sy = f64::from(client.height()) / self.height;
        let edge = |v: f64, scale: f64, origin: i32, up: bool| {
            let p = v * scale;
            let p = if up { p.ceil() } else { p.floor() };
            i32::try_from(p.clamp(-1e9, 1e9) as i64 + i64::from(origin)).ok()
        };
        Some(RectI32::new(
            edge(left, sx, client.left, false)?,
            edge(top, sy, client.top, false)?,
            edge(right, sx, client.left, true)?,
            edge(bottom, sy, client.top, true)?,
        ))
    }

    fn map_axis(point: i32, client: i32, css: f64) -> f64 {
        // resolve_point rounds to an integer client position. Chromium truncates
        // fractional mouse coordinates, so round back to the nearest CSS pixel.
        let scaled = f64::from(point) * css / f64::from(client);
        if css < f64::from(client) {
            scaled.round().min(css.ceil() - 1.0)
        } else {
            scaled
        }
    }

    fn map_point(self, window: &WindowInfo, x: i32, y: i32) -> Result<(f64, f64), CoreError> {
        let w = window.client_rect.width();
        let h = window.client_rect.height();
        if x < 0 || y < 0 || x >= w || y >= h {
            return Err(CoreError::TargetMismatch);
        }
        Ok((
            Self::map_axis(x, w, self.width),
            Self::map_axis(y, h, self.height),
        ))
    }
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

fn fetch_cdp_targets_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<Vec<CdpTargetInfo>, CoreError> {
    let host = validate_loopback_host(host)?;
    let body = http_get_loopback_until(&host, port, "/json/list", deadline)?;
    serde_json::from_str(&body)
        .map_err(|e| cdp_err(format!("failed to parse CDP /json/list: {e}")))
}

fn select_target_ws_url(
    targets: &[CdpTargetInfo],
    window: &WindowInfo,
    title_filter: Option<&str>,
) -> Option<String> {
    let title = window.title.trim().to_ascii_lowercase();
    let filter = title_filter.unwrap_or_default().to_ascii_lowercase();
    let mut matches = targets.iter().filter(|target| {
        let page = target.title.trim().to_ascii_lowercase();
        target.target_type == "page"
            && !page.is_empty()
            && page.contains(&filter)
            && (title == page
                || title.strip_prefix(&page).is_some_and(|tail| {
                    tail.starts_with(" - ") || tail.starts_with(" — ") || tail.starts_with(" – ")
                }))
    });
    let hit = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    hit.web_socket_debugger_url.clone()
}

pub(crate) fn connect_loopback(host: &str, port: u16) -> Result<TcpStream, CoreError> {
    connect_loopback_with_timeout(host, port, IO_TIMEOUT, IO_TIMEOUT)
}

pub(crate) fn connect_loopback_with_timeout(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<TcpStream, CoreError> {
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
    let stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| cdp_err(format!("connect {addr}: {e}")))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    Ok(stream)
}

fn remaining_until(deadline: Instant) -> Result<Duration, CoreError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(cdp_err("CDP operation timed out"))
    } else {
        Ok(remaining)
    }
}

pub(crate) fn write_all_until(
    stream: &mut TcpStream,
    buf: &[u8],
    deadline: Instant,
) -> Result<(), CoreError> {
    let mut written = 0usize;
    while written < buf.len() {
        let remaining = remaining_until(deadline)?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|e| cdp_err(format!("set_write_timeout failed: {e}")))?;
        match stream.write(&buf[written..]) {
            Ok(0) => {
                return Err(cdp_err(
                    "WriteZero: socket accepted 0 bytes before write completed",
                ));
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(cdp_err(format!("socket write failed: {e}"))),
        }
    }
    Ok(())
}

pub(crate) fn read_exact_until(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
) -> Result<(), CoreError> {
    let mut read_len = 0usize;
    while read_len < buf.len() {
        let remaining = remaining_until(deadline)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|e| cdp_err(format!("set_read_timeout failed: {e}")))?;
        match stream.read(&mut buf[read_len..]) {
            Ok(0) => {
                return Err(cdp_err(
                    "UnexpectedEof: socket closed before read completed",
                ));
            }
            Ok(n) => read_len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(cdp_err(format!("socket read failed: {e}"))),
        }
    }
    Ok(())
}

fn http_get_loopback_until(
    host: &str,
    port: u16,
    path: &str,
    deadline: Instant,
) -> Result<String, CoreError> {
    let rem = remaining_until(deadline)?;
    let mut stream = connect_loopback_with_timeout(host, port, rem, rem)?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    write_all_until(&mut stream, req.as_bytes(), deadline)?;
    let rem = remaining_until(deadline)?;
    let (code, body) =
        crate::loopback::read_response(stream, 4 * 1024 * 1024, rem).map_err(|_| {
            cdp_err("Incomplete CDP discovery response / CDPの対象一覧を受信できませんでした")
        })?;
    if code != 200 {
        return Err(cdp_err(
            "CDP discovery failed / CDPの対象一覧を確認できませんでした",
        ));
    }
    String::from_utf8(body).map_err(|_| cdp_err("Invalid CDP response / CDPの応答が不正です"))
}

fn send_cdp_with_deadline(
    ws: &mut WsClient,
    local_msg_id: &mut u64,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, CoreError> {
    *local_msg_id += 1;
    let id = *local_msg_id;
    let payload = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    ws.send_text_until(&payload.to_string(), deadline)?;
    while Instant::now() < deadline {
        let txt = ws.read_text_until(deadline)?;
        let mut val: Value = serde_json::from_str(&txt)
            .map_err(|e| cdp_err(format!("invalid CDP JSON response: {e}")))?;
        if val.get("id").and_then(Value::as_u64) == Some(id) {
            if val.get("error").is_some() {
                return Err(cdp_err(format!("CDP error on '{method}'")));
            }
            return val
                .get_mut("result")
                .filter(|r| r.is_object())
                .map(Value::take)
                .ok_or_else(|| {
                    cdp_err("Missing CDP response. / CDP の応答を確認できません。")
                });
        }
    }
    Err(cdp_err(format!(
        "timed out waiting for CDP response to '{method}'"
    )))
}

fn http_get_loopback(host: &str, port: u16, path: &str) -> Result<String, CoreError> {
    let mut stream = connect_loopback(host, port)?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| cdp_err(format!("HTTP GET write failed: {e}")))?;
    let (code, body) = crate::loopback::read_response(stream, 4 * 1024 * 1024, IO_TIMEOUT)
        .map_err(|_| {
            cdp_err("Incomplete CDP discovery response / CDPの対象一覧を受信できませんでした")
        })?;
    if code != 200 {
        return Err(cdp_err(
            "CDP discovery failed / CDPの対象一覧を確認できませんでした",
        ));
    }
    String::from_utf8(body).map_err(|_| cdp_err("Invalid CDP response / CDPの応答が不正です"))
}

/// Minimal RFC 6455 loopback WebSocket client for CDP messaging.
pub(crate) struct WsClient {
    pub(crate) url: String,
    stream: TcpStream,
    mask_seed: u64,
}

impl WsClient {
    /// Connects to a loopback WebSocket while enforcing a single absolute `deadline` across
    /// TCP connect, handshake write, and every handshake header byte read.
    pub(crate) fn connect_until(ws_url: &str, deadline: Instant) -> Result<Self, CoreError> {
        let stripped = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| cdp_err(format!("unsupported WebSocket URL '{ws_url}' (expected ws://)")))?;
        let (authority, path) = match stripped.find('/') {
            Some(idx) => (&stripped[..idx], &stripped[idx..]),
            None => (stripped, "/"),
        };
        let (host, port) = parse_host_port(authority, 9222)?;
        let host = validate_loopback_host(&host)?;
        let rem = remaining_until(deadline)?;
        let mut stream = connect_loopback_with_timeout(&host, port, rem, rem)?;

        let nonce = EngineState::now_ms().to_le_bytes();
        let mut key_bytes = [0u8; 16];
        key_bytes[..8].copy_from_slice(&nonce);
        key_bytes[8..].copy_from_slice(&0x6372_756e_6368_6d73u64.to_le_bytes());
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);

        let handshake = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        write_all_until(&mut stream, handshake.as_bytes(), deadline)?;

        let mut header_buf = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !header_buf.ends_with(b"\r\n\r\n") {
            read_exact_until(&mut stream, &mut byte, deadline)?;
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
            url: ws_url.into(),
            stream,
            mask_seed: EngineState::now_ms().wrapping_add(0x9e37_79b9_7f4a_7c15),
        })
    }

    fn send_frame_until(
        &mut self,
        opcode: u8,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<(), CoreError> {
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
        write_all_until(&mut self.stream, &frame, deadline)
    }

    pub(crate) fn send_text_until(&mut self, text: &str, deadline: Instant) -> Result<(), CoreError> {
        self.send_frame_until(0x1, text.as_bytes(), deadline)
    }

    pub(crate) fn read_text_until(&mut self, deadline: Instant) -> Result<String, CoreError> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            read_exact_until(&mut self.stream, &mut hdr, deadline)?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = hdr[1] & 0x7f;
            let payload_len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut b = [0u8; 2];
                    read_exact_until(&mut self.stream, &mut b, deadline)?;
                    usize::from(u16::from_be_bytes(b))
                }
                _ => {
                    let mut b = [0u8; 8];
                    read_exact_until(&mut self.stream, &mut b, deadline)?;
                    usize::try_from(u64::from_be_bytes(b))
                        .map_err(|_| cdp_err("Invalid frame size / フレーム長が無効です"))?
                }
            };
            if payload_len.saturating_add(assembled.len()) > 32 * 1024 * 1024 {
                return Err(cdp_err("WS frame exceeds 32 MiB safety limit"));
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                read_exact_until(&mut self.stream, &mut m, deadline)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            read_exact_until(&mut self.stream, &mut payload, deadline)?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                0x9 => {
                    let _ = self.send_frame_until(0xA, &payload, deadline);
                }
                0xA => {}
                0x8 => {
                    return Err(cdp_err("CDP WebSocket closed by server"));
                }
                0x1 | 0x0 => {
                    if fin && opcode == 0x1 && assembled.is_empty() {
                        return String::from_utf8(payload)
                            .map_err(|_| cdp_err("Invalid CDP text / CDPの応答が不正です"));
                    }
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

    pub(crate) fn connect(ws_url: &str) -> Result<Self, CoreError> {
        Self::connect_with_timeout(ws_url, IO_TIMEOUT, IO_TIMEOUT)
    }

    pub(crate) fn connect_with_timeout(
        ws_url: &str,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self, CoreError> {
        Self::connect_with_timeouts(ws_url, connect_timeout, io_timeout, io_timeout)
    }

    /// Connects to a loopback WebSocket using a dedicated `handshake_timeout` while waiting for
    /// the HTTP `101 Switching Protocols` response (e.g. while the user clicks "Allow" on
    /// Chrome's remote debugging approval dialog), then switches the socket to `io_timeout`.
    pub(crate) fn connect_with_timeouts(
        ws_url: &str,
        connect_timeout: Duration,
        handshake_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self, CoreError> {
        let stripped = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| cdp_err(format!("unsupported WebSocket URL '{ws_url}' (expected ws://)")))?;
        let (authority, path) = match stripped.find('/') {
            Some(idx) => (&stripped[..idx], &stripped[idx..]),
            None => (stripped, "/"),
        };
        let (host, port) = parse_host_port(authority, 9222)?;
        let host = validate_loopback_host(&host)?;
        let mut stream = connect_loopback_with_timeout(&host, port, connect_timeout, io_timeout)?;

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

        let _ = stream.set_read_timeout(Some(handshake_timeout));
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

        let _ = stream.set_read_timeout(Some(io_timeout));
        let _ = stream.set_write_timeout(Some(io_timeout));

        Ok(Self {
            url: ws_url.into(),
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

    pub(crate) fn send_text(&mut self, text: &str) -> Result<(), CoreError> {
        self.send_frame(0x1, text.as_bytes())
    }

    pub(crate) fn read_text(&mut self) -> Result<String, CoreError> {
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
                    usize::try_from(u64::from_be_bytes(b))
                        .map_err(|_| cdp_err("Invalid frame size / フレーム長が無効です"))?
                }
            };
            if payload_len.saturating_add(assembled.len()) > 32 * 1024 * 1024 {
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
                    if fin && opcode == 0x1 && assembled.is_empty() {
                        return String::from_utf8(payload)
                            .map_err(|_| cdp_err("Invalid CDP text / CDPの応答が不正です"));
                    }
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
        ImageFormat::Jpeg if bytes.starts_with(&[0xff, 0xd8]) => {
            let mut data = &bytes[2..];
            while data.first() == Some(&0xff) {
                while data.first() == Some(&0xff) {
                    data = data.get(1..)?;
                }
                let marker = *data.first()?;
                let size = usize::from(u16::from_be_bytes([*data.get(1)?, *data.get(2)?]));
                if size < 2 || marker == 0xda || marker == 0xd9 {
                    return None;
                }
                let segment = data.get(1..=size)?;
                if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                    let h = u16::from_be_bytes([*segment.get(3)?, *segment.get(4)?]);
                    let w = u16::from_be_bytes([*segment.get(5)?, *segment.get(6)?]);
                    return Some((u32::from(w), u32::from(h)));
                }
                data = data.get(1 + size..)?;
            }
            None
        }
        _ => None,
    }
}

// DOMSnapshot uses document CSS pixels. Map through the same visual viewport
// as CDP capture, not the native window frame or the encoded image dimensions.
const TREE_STYLES: [&str; 10] = [
    "visibility",
    "display",
    "opacity",
    "content-visibility",
    "overflow-x",
    "overflow-y",
    "clip-path",
    "clip",
    "filter",
    "pointer-events",
];

struct TreeLayout<'a> {
    strings: &'a Value,
    doc: &'a Value,
    indices: HashMap<u64, usize>,
    rows: HashMap<usize, usize>,
    viewport: Viewport,
    client: RectI32,
}

fn indexed_string<'a>(strings: &'a Value, index: &Value) -> Option<&'a str> {
    strings
        .get(usize::try_from(index.as_u64()?).ok()?)?
        .as_str()
}

impl<'a> TreeLayout<'a> {
    fn parse(
        snapshot: &'a Value,
        metrics: &Value,
        client: RectI32,
        frame: Option<&str>,
        root: &UiElementNode,
    ) -> Option<Self> {
        let viewport = Viewport::parse(metrics)?;
        let css = metrics
            .get("cssVisualViewport")
            .or_else(|| metrics.get("cssLayoutViewport"))?;
        let strings = snapshot.get("strings")?;
        // Do not flatten child documents into the top-level viewport.
        let doc = snapshot["documents"].as_array()?.first()?;
        let ids = doc["nodes"]["backendNodeId"].as_array()?;
        let document_id = ids.first()?.as_u64()?;
        let root_id = root
            .element_id
            .strip_prefix("cdp:")
            .and_then(|v| v.parse::<u64>().ok());
        if client.is_empty()
            || document_id == 0
            || (root_id.is_none() && frame.is_none())
            || root_id.is_some_and(|id| id != document_id)
            || frame.is_some_and(|id| indexed_string(strings, &doc["frameId"]) != Some(id))
        {
            return None;
        }
        // Reject a scroll race. A zoomed visual viewport can be offset inside the layout viewport.
        for (axis, scroll, offset) in [
            ("pageX", "scrollOffsetX", "offsetX"),
            ("pageY", "scrollOffsetY", "offsetY"),
        ] {
            let page = css[axis].as_f64()?;
            let delta = css.get(offset).map_or(Some(0.0), Value::as_f64)?;
            if (page - delta - doc[scroll].as_f64()?).abs() > 1.0 {
                return None;
            }
        }
        let mut indices = HashMap::new();
        for (index, id) in ids.iter().enumerate() {
            if let Some(id) = id.as_u64().filter(|id| *id != 0) {
                if indices.insert(id, index).is_some() {
                    return None;
                }
            }
        }
        let mut rows = HashMap::new();
        for (row, id) in doc["layout"]["nodeIndex"].as_array()?.iter().enumerate() {
            let index = usize::try_from(id.as_u64()?).ok()?;
            if index >= ids.len() || rows.insert(index, row).is_some() {
                return None;
            }
        }
        Some(Self {
            strings,
            doc,
            indices,
            rows,
            viewport,
            client,
        })
    }

    fn apply(&self, node: &mut UiElementNode, ignored: &HashSet<u64>) {
        let id = node
            .element_id
            .strip_prefix("cdp:")
            .and_then(|v| v.parse::<u64>().ok());
        let rect = id.and_then(|id| {
            self.visible_rect(*self.indices.get(&id)?, node)
                .filter(|_| !ignored.contains(&id))
        });
        if let Some(rect) = rect {
            node.bounding_rect = rect;
            node.offscreen = false;
        }
        for child in &mut node.children {
            self.apply(child, ignored);
        }
    }

    fn visible_rect(&self, index: usize, node: &mut UiElementNode) -> Option<RectI32> {
        let nodes = &self.doc["nodes"];
        let layout = &self.doc["layout"];
        let vp = self.viewport;
        let (mut left, mut top) = (vp.scroll_x, vp.scroll_y);
        let (mut right, mut bottom) = (left + vp.width, top + vp.height);
        let mut current = index;
        // Bound traversal even for malformed parent links and extremely deep pages.
        for _ in 0..128 {
            if current == 0 {
                break;
            }
            let attrs = nodes["attributes"][current].as_array()?;
            let (pairs, tail) = attrs.as_chunks::<2>();
            if !tail.is_empty() {
                return None;
            }
            let mut hidden = false;
            for [key, value] in pairs {
                let key = indexed_string(self.strings, key)?;
                if matches!(key, "hidden" | "inert")
                    || (key == "aria-hidden"
                        && indexed_string(self.strings, value)?.eq_ignore_ascii_case("true"))
                {
                    hidden = true;
                }
                if key == "disabled"
                    || (key == "aria-disabled"
                        && indexed_string(self.strings, value)?.eq_ignore_ascii_case("true"))
                {
                    node.enabled = false;
                }
                if key == "type"
                    && indexed_string(self.strings, value)?.eq_ignore_ascii_case("password")
                {
                    node.value = None;
                }
            }
            if hidden {
                return None;
            }
            let row = *self.rows.get(&current)?;
            let style = |i: usize| indexed_string(self.strings, &layout["styles"][row][i]);
            let opacity = style(2)?.parse::<f64>().ok()?;
            if style(0)? != "visible"
                || matches!(style(1)?, "" | "none")
                || !opacity.is_finite()
                || opacity <= 0.0
                || !matches!(style(3)?, "visible" | "auto")
                || style(6)? != "none"
                || style(7)? != "auto"
                || style(8)? != "none"
            {
                return None;
            }
            if current == index && style(9)? == "none" {
                node.enabled = false;
            }
            let bounds = &layout["bounds"][row];
            let x = bounds[0].as_f64()?;
            let y = bounds[1].as_f64()?;
            let w = bounds[2].as_f64()?;
            let h = bounds[3].as_f64()?;
            if current == index || style(4)? != "visible" {
                left = left.max(x);
                right = right.min(x + w);
            }
            if current == index || style(5)? != "visible" {
                top = top.max(y);
                bottom = bottom.min(y + h);
            }
            if right <= left || bottom <= top {
                return None;
            }
            let parent = usize::try_from(nodes["parentIndex"][current].as_u64()?).ok()?;
            if parent >= current {
                return None;
            }
            current = parent;
        }
        if current != 0 || index == 0 {
            return None;
        }
        let c = self.client;
        let x = |v: f64| f64::from(c.left) + (v - vp.scroll_x) * f64::from(c.width()) / vp.width;
        let y = |v: f64| f64::from(c.top) + (v - vp.scroll_y) * f64::from(c.height()) / vp.height;
        // Round inward so subpixel remnants cannot create a fictitious target.
        RectI32::new(
            x(left).ceil() as i32,
            y(top).ceil() as i32,
            x(right).floor() as i32,
            y(bottom).floor() as i32,
        )
        .intersect(&c)
    }
}

fn is_cdp_non_input_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "rootwebarea"
            | "statictext"
            | "inlinetextbox"
            | "button"
            | "link"
            | "heading"
            | "paragraph"
            | "generic"
            | "group"
            | "list"
            | "listitem"
            | "tab"
            | "tabpanel"
            | "tablist"
            | "menu"
            | "menuitem"
            | "menubar"
            | "dialog"
            | "alert"
            | "alertdialog"
            | "status"
            | "img"
            | "image"
            | "labeltext"
            | "table"
            | "row"
            | "cell"
            | "columnheader"
            | "rowheader"
            | "region"
            | "main"
            | "navigation"
            | "banner"
            | "contentinfo"
            | "complementary"
            | "article"
            | "section"
            | "separator"
            | "toolbar"
            | "tree"
            | "treeitem"
            | "document"
            | "linebreak"
            | "webarea"
    )
}

fn build_ax_tree(
    nodes: &[Value],
    max_depth: usize,
    max_elements: usize,
) -> (UiElementNode, usize, bool) {
    let mut complete = !nodes.is_empty();
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    for n in nodes {
        match n.get("nodeId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(id) => {
                if by_id.insert(id.to_string(), n).is_some() {
                    complete = false;
                }
            }
            None => complete = false,
        }
    }
    let root_frame = nodes.first().and_then(|n| n.get("frameId").and_then(Value::as_str));
    let root_id = nodes
        .first()
        .and_then(|n| n.get("nodeId").and_then(Value::as_str))
        .unwrap_or("root");
    let mut count = 0usize;
    let mut visited = HashSet::new();
    let tree = build_ax_node(
        root_id,
        &by_id,
        root_frame,
        0,
        max_depth,
        max_elements,
        &mut count,
        &mut visited,
        &mut complete,
        None,
    );
    if visited.len() < by_id.len() {
        complete = false;
    }
    (tree, count, complete)
}

#[allow(clippy::too_many_arguments)]
fn build_ax_node(
    node_id: &str,
    by_id: &HashMap<String, &Value>,
    root_frame: Option<&str>,
    depth: usize,
    max_depth: usize,
    max_elements: usize,
    count: &mut usize,
    visited: &mut HashSet<String>,
    complete: &mut bool,
    parent_id: Option<String>,
) -> UiElementNode {
    *count += 1;
    let Some(val) = by_id.get(node_id) else {
        *complete = false;
        return UiElementNode {
            element_id: format!("ax:{node_id}"),
            name: String::new(),
            control_type: "Unknown".into(),
            automation_id: node_id.into(),
            class_name: "AXNode".into(),
            bounding_rect: RectI32::new(0, 0, 0, 0),
            enabled: false,
            offscreen: true,
            value: None,
            toggle_state: None,
            supported_patterns: Vec::new(),
            parent_id,
            children: Vec::new(),
            protection: FieldProtection::Unknown,
        };
    };
    if !visited.insert(node_id.to_string()) {
        *complete = false;
    }

    let properties = val.get("properties").and_then(Value::as_array);
    let property = |name: &str| {
        properties?
            .iter()
            .find(|p| p["name"] == name)?
            .pointer("/value/value")
    };

    let other_frame = val
        .get("frameId")
        .and_then(Value::as_str)
        .is_some_and(|id| root_frame.is_some_and(|rf| id != rf));
    let is_ignored = val.get("ignored").and_then(Value::as_bool) == Some(true)
        || property("hidden").and_then(Value::as_bool) == Some(true);
    if other_frame || is_ignored {
        *complete = false;
    }

    let role_opt = val
        .pointer("/role/value")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Unknown"));
    let role = role_opt.unwrap_or("Unknown").to_string();

    let name = match val.pointer("/name/value") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            *complete = false;
            String::new()
        }
    };
    let raw_value = match val.pointer("/value/value") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            *complete = false;
            None
        }
    };

    let backend = val
        .get("backendDOMNodeId")
        .and_then(Value::as_u64)
        .filter(|n| *n != 0);
    let elem_id = backend
        .map(|id| format!("cdp:{id}"))
        .unwrap_or_else(|| format!("ax:{node_id}"));

    let editable = property("editable").is_some_and(|v| {
        v.as_bool() == Some(true) || v.as_str().is_some_and(|s| !s.is_empty() && s != "false")
    });
    let protection = if other_frame || is_ignored {
        FieldProtection::Unknown
    } else if role_opt.is_none() {
        *complete = false;
        FieldProtection::Unknown
    } else if property("protected").and_then(Value::as_bool) == Some(true)
        || role.eq_ignore_ascii_case("password")
    {
        FieldProtection::Protected
    } else if property("protected").and_then(Value::as_bool) == Some(false) {
        FieldProtection::Public
    } else if property("protected").is_some() {
        *complete = false;
        FieldProtection::Unknown
    } else if is_cdp_non_input_role(&role) && !editable {
        FieldProtection::Public
    } else {
        *complete = false;
        FieldProtection::Unknown
    };

    let value = if protection == FieldProtection::Public {
        raw_value
    } else {
        None
    };
    let toggle = property("checked").and_then(|v| match v.as_str() {
        _ if v.as_bool() == Some(true) => Some("on".to_string()),
        _ if v.as_bool() == Some(false) => Some("off".to_string()),
        Some("true") => Some("on".to_string()),
        Some("false") => Some("off".to_string()),
        Some("mixed") => Some("indeterminate".to_string()),
        _ => None,
    });

    let mut children = Vec::new();
    match val.get("childIds") {
        None => {
            // Omitted childIds cannot prove a leaf at any depth (fail-closed for disappears).
            *complete = false;
        }
        Some(child_ids_val) => match child_ids_val.as_array() {
            None => *complete = false,
            Some(child_ids) => {
                if depth >= max_depth {
                    if !child_ids.is_empty() {
                        *complete = false;
                    }
                } else {
                    for cid in child_ids {
                        if *count >= max_elements {
                            *complete = false;
                            break;
                        }
                        if let Some(cid_str) = cid.as_str().filter(|s| !s.is_empty()) {
                            children.push(build_ax_node(
                                cid_str,
                                by_id,
                                root_frame,
                                depth + 1,
                                max_depth,
                                max_elements,
                                count,
                                visited,
                                complete,
                                Some(elem_id.clone()),
                            ));
                        } else {
                            *complete = false;
                        }
                    }
                }
            }
        },
    }

    UiElementNode {
        element_id: elem_id,
        name,
        control_type: role,
        automation_id: node_id.to_string(),
        class_name: "AXNode".into(),
        bounding_rect: RectI32::new(0, 0, 0, 0),
        enabled: property("disabled").and_then(Value::as_bool) != Some(true),
        offscreen: true,
        value,
        toggle_state: toggle,
        supported_patterns: if backend.is_some() {
            vec!["CdpInvoke".into()]
        } else {
            Vec::new()
        },
        parent_id,
        children,
        protection,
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
    let tag_opt = val
        .get("nodeName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let tag = tag_opt.unwrap_or("DOMNode").to_string();
    let attribute = |key: &str| {
        val.get("attributes")?
            .as_array()?
            .as_chunks::<2>()
            .0
            .iter()
            .find(|a| a[0].as_str().is_some_and(|s| s.eq_ignore_ascii_case(key)))?[1]
            .as_str()
    };
    let enabled = attribute("disabled").is_none()
        && !attribute("aria-disabled").is_some_and(|s| s.eq_ignore_ascii_case("true"));
    let is_input = tag.eq_ignore_ascii_case("INPUT");
    let protection = if tag_opt.is_none() {
        FieldProtection::Unknown
    } else if attribute("type").is_some_and(|s| s.eq_ignore_ascii_case("password")) {
        FieldProtection::Protected
    } else if is_input {
        if attribute("type").is_some_and(|s| !s.is_empty()) {
            FieldProtection::Public
        } else {
            FieldProtection::Unknown
        }
    } else if matches!(
        tag.to_ascii_uppercase().as_str(),
        "#TEXT"
            | "#DOCUMENT"
            | "HTML"
            | "BODY"
            | "DIV"
            | "SPAN"
            | "P"
            | "A"
            | "BUTTON"
            | "LABEL"
            | "H1"
            | "H2"
            | "H3"
            | "H4"
            | "H5"
            | "H6"
            | "UL"
            | "OL"
            | "LI"
            | "TABLE"
            | "TR"
            | "TD"
            | "TH"
            | "SECTION"
            | "MAIN"
            | "HEADER"
            | "FOOTER"
            | "NAV"
            | "DIALOG"
            | "FORM"
    ) {
        FieldProtection::Public
    } else {
        FieldProtection::Unknown
    };
    let value = val
        .get("nodeValue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && protection == FieldProtection::Public)
        .map(ToString::to_string);
    let backend = val
        .get("backendNodeId")
        .and_then(Value::as_u64)
        .filter(|n| *n != 0);
    let elem_id = backend
        .map(|id| format!("cdp:{id}"))
        .unwrap_or_else(|| format!("dom:{node_id}"));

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
        enabled,
        offscreen: true,
        value,
        toggle_state: match attribute("aria-checked") {
            Some("true") => Some("on".into()),
            Some("false") => Some("off".into()),
            Some("mixed") => Some("indeterminate".into()),
            _ => None,
        },
        supported_patterns: if backend.is_some() {
            vec!["CdpInvoke".into()]
        } else {
            Vec::new()
        },
        parent_id,
        children,
        protection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_fixture() -> (Value, Value, RectI32) {
        let styles = json!([1, 2, 3, 1, 1, 1, 4, 5, 4, 5]);
        let snapshot = json!({
            "strings":["main","visible","block","1","none","auto","hidden","0",
                       "disabled","type","password","fixture-secret","aria-hidden","true"],
            "documents":[{
                "frameId":0,"scrollOffsetX":10,"scrollOffsetY":100,
                "nodes":{"backendNodeId":[1,2,7],"parentIndex":[-1,0,1],
                         "attributes":[[],[],[]],"inputValue":{"index":[2],"value":[11]}},
                "layout":{"nodeIndex":[1,2],"bounds":[[0,0,1000,500],[20,120,60,20]],
                          "styles":[styles,styles]}
            },{"nodes":{"backendNodeId":[77]}}]
        });
        let metrics = json!({"cssVisualViewport":{
            "pageX":10,"pageY":110,"offsetY":10,"clientWidth":100,"clientHeight":50,
            "scale":1.5,"zoom":2
        }});
        (snapshot, metrics, RectI32::new(-100, 30, 100, 180))
    }

    fn layout_ax() -> UiElementNode {
        build_ax_tree(
            &[
                json!({"nodeId":"root","backendDOMNodeId":1,"childIds":["a","frame"]}),
                json!({"nodeId":"a","backendDOMNodeId":7,"role":{"value":"button"}}),
                json!({"nodeId":"frame","backendDOMNodeId":77}),
            ],
            4,
            8,
        )
        .0
    }

    #[test]
    fn tree_bounds_follow_visual_viewport_and_clip_to_scrolling_parent() {
        let (mut snap, metrics, client) = layout_fixture();
        let mut root = layout_ax();
        TreeLayout::parse(&snap, &metrics, client, Some("main"), &root)
            .unwrap()
            .apply(&mut root, &HashSet::new());
        assert_eq!(
            root.children[0].bounding_rect,
            RectI32::new(-80, 60, 40, 120)
        );
        assert!(!root.children[0].offscreen);
        assert!(root.children[1].offscreen && root.children[1].bounding_rect.is_empty());
        assert!(!serde_json::to_string(&root)
            .unwrap()
            .contains("fixture-secret"));

        let layout = &mut snap["documents"][0]["layout"];
        layout["styles"][0][4] = json!(6);
        layout["bounds"][0] = json!([0, 0, 45, 500]);
        layout["bounds"][1] = json!([0, 90, 60, 35]);
        let mut root = layout_ax();
        TreeLayout::parse(&snap, &metrics, client, None, &root)
            .unwrap()
            .apply(&mut root, &HashSet::new());
        assert_eq!(
            root.children[0].bounding_rect,
            RectI32::new(-100, 30, -30, 75)
        );
    }

    #[test]
    fn tree_layout_fails_closed_for_missing_hidden_or_mismatched_geometry() {
        let (snap, metrics, client) = layout_fixture();
        for (path, value) in [
            ("/layout/bounds/1", json!([120, 120, 60, 20])),
            ("/layout/bounds/1", json!([20, 120, 0, 20])),
            ("/layout/bounds/1", json!([20, 120, 60])),
            ("/layout/styles/0/2", json!(7)),
            ("/layout/styles/1/0", json!(6)),
            ("/layout/styles/1/0", json!(999)),
            ("/nodes/parentIndex/2", json!(2)),
            ("/nodes/attributes/1", json!([6, 1])),
            ("/nodes/attributes/1", json!([12, 13])),
        ] {
            let mut s = snap.clone();
            *s["documents"][0].pointer_mut(path).unwrap() = value;
            let mut root = layout_ax();
            TreeLayout::parse(&s, &metrics, client, None, &root)
                .unwrap()
                .apply(&mut root, &HashSet::new());
            assert!(
                root.children[0].offscreen && root.children[0].bounding_rect.is_empty(),
                "{path}"
            );
        }
        let mut root = layout_ax();
        assert!(TreeLayout::parse(&snap, &metrics, client, Some("other"), &root).is_none());
        assert!(TreeLayout::parse(&snap, &Value::Null, client, None, &root).is_none());
        let mut moved = metrics.clone();
        moved["cssVisualViewport"]["pageY"] = json!(200);
        assert!(TreeLayout::parse(&snap, &moved, client, None, &root).is_none());
        TreeLayout::parse(&snap, &metrics, client, None, &root)
            .unwrap()
            .apply(&mut root, &HashSet::from([7]));
        assert!(root.children[0].offscreen && root.children[0].bounding_rect.is_empty());
    }

    #[test]
    fn secure_field_css_rects_map_to_desktop_pixels_outward() {
        // 400x300 CSS visual viewport shown in an 800x600 client area at (100, 50).
        let view = Viewport::parse(&json!({"cssVisualViewport":
            {"clientWidth":400.0,"clientHeight":300.0,"pageX":30.0,"pageY":900.0}}))
        .unwrap();
        let id = WindowId::new(1, 2, 3);
        let mut win = WindowInfo {
            window_id: id,
            canonical_id: id.canonical(),
            hwnd: 1,
            pid: 2,
            process_start_time_100ns: 3,
            app_name: "chrome".into(),
            title: "Sign in".into(),
            class_name: "Chrome_WidgetWin_1".into(),
            window_rect: RectI32::new(90, 0, 910, 660),
            client_rect: RectI32::new(100, 50, 900, 650),
            dpi: 192,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![],
            is_elevated: None,
        };
        assert_eq!(
            view.css_rect_to_desktop(&win, 10.0, 20.0, 30.5, 40.25),
            Some(RectI32::new(120, 90, 161, 131))
        );
        // Scrolling never shifts visual-viewport-relative rectangles.
        assert_eq!(
            view.css_rect_to_desktop(&win, -5.0, 0.0, 0.0, 1.0),
            Some(RectI32::new(90, 50, 100, 52))
        );
        win.client_rect = RectI32::default();
        assert_eq!(view.css_rect_to_desktop(&win, 0.0, 0.0, 1.0, 1.0), None);
        assert!(SECURE_FIELD_JS.contains("password") && !SECURE_FIELD_JS.contains(".value"));
    }

    #[test]
    fn dom_layout_preserves_disabled_and_protected_states_without_ax() {
        let (mut snap, metrics, client) = layout_fixture();
        snap["documents"][0]["nodes"]["attributes"][2] = json!([8, 1, 9, 10]);
        let dom = json!({"backendNodeId":1,"children":[
            {"nodeName":"INPUT","backendNodeId":7,"nodeValue":"fixture-secret"}
        ]});
        let mut root = build_dom_tree(&dom, 0, 4, 8, &mut 0, None);
        assert!(root.children[0].offscreen);
        TreeLayout::parse(&snap, &metrics, client, None, &root)
            .unwrap()
            .apply(&mut root, &HashSet::new());
        let input = &root.children[0];
        assert!(!input.offscreen && !input.enabled && !input.bounding_rect.is_empty());
        assert_eq!(input.value, None);
    }

    #[test]
    fn capture_pixels_round_trip_without_scrollbar_drift() {
        for (client, css) in [(784, 769), (632, 474)] {
            for pixel in 0..css {
                let point = (f64::from(pixel * client) / f64::from(css)).round() as i32;
                assert_eq!(
                    Viewport::map_axis(point, client, f64::from(css)),
                    f64::from(pixel)
                );
            }
        }
        assert_eq!(Viewport::map_axis(799, 800, 300.0), 299.0);
    }

    #[test]
    fn cdp_tree_states_do_not_leak_protected_values_or_claim_disabled_targets() {
        let dom = json!({
            "nodeName":"INPUT","nodeValue":"fixture","backendNodeId":18,
            "attributes":["type","password","disabled","","aria-checked","mixed"]
        });
        let node = build_dom_tree(&dom, 0, 2, 10, &mut 0, None);
        assert!(!node.enabled);
        assert_eq!(node.value, None);
        assert_eq!(node.toggle_state.as_deref(), Some("indeterminate"));
        let ax = json!({
            "nodeId":"1","backendDOMNodeId":18,"value":{"value":"fixture"},
            "properties":[{"name":"checked","value":{"value":true}},
                {"name":"protected","value":{"value":true}}]
        });
        let (root, count, _) = build_ax_tree(&[ax], 2, 10);
        assert_eq!(count, 1);
        assert_eq!(root.element_id, node.element_id);
        assert_eq!(root.value, None);
        assert_eq!(root.toggle_state.as_deref(), Some("on"));
    }

    #[test]
    fn ws_client_uses_handshake_timeout_then_restores_io_timeout() {
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).unwrap();
                req.push(b[0]);
            }
            // Delay the HTTP 101 Upgrade response (100ms > 30ms io_timeout, < 500ms handshake_timeout).
            std::thread::sleep(Duration::from_millis(100));
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
            // Hold the connection open silently until client verifies post-handshake io_timeout.
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        });

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/delayed-approval");
        let io_timeout = Duration::from_millis(30);
        let mut client = WsClient::connect_with_timeouts(
            &ws_url,
            Duration::from_millis(200),
            Duration::from_millis(500),
            io_timeout,
        )
        .expect("delayed 101 upgrade must succeed within handshake_timeout");

        assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout));

        // Post-handshake read must use the short io_timeout (not the long handshake_timeout).
        let t0 = Instant::now();
        assert!(client.read_text().is_err());
        assert!(
            t0.elapsed() < Duration::from_millis(350),
            "post-handshake read should time out promptly at io_timeout, elapsed={:?}",
            t0.elapsed()
        );

        let _ = done_tx.send(());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn ax_tree_protection_and_completeness_rules() {
        // 1. Clean non-input tree with explicit leaf childIds is complete and Public.
        let (root, _, complete) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":["2"]}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Hello"},"childIds":[]}),
            ],
            4,
            10,
        );
        assert!(complete);
        assert_eq!(root.protection, FieldProtection::Public);
        assert_eq!(root.children[0].protection, FieldProtection::Public);

        // 2. Missing role -> Unknown & complete=false.
        let (root, _, complete) = build_ax_tree(&[json!({"nodeId":"1","childIds":[]})], 4, 10);
        assert!(!complete);
        assert_eq!(root.protection, FieldProtection::Unknown);

        // 3. Input role (textbox) with omitted `protected` -> Unknown & complete=false;
        //    explicit `protected: false` -> Public & complete=true.
        let (root_omitted, _, comp_omitted) = build_ax_tree(
            &[json!({"nodeId":"1","role":{"value":"textbox"},"name":{"value":"Name"},"childIds":[]})],
            4,
            10,
        );
        assert!(!comp_omitted);
        assert_eq!(root_omitted.protection, FieldProtection::Unknown);

        let (root_pub, _, comp_pub) = build_ax_tree(
            &[json!({
                "nodeId":"1",
                "role":{"value":"textbox"},
                "name":{"value":"Name"},
                "properties":[{"name":"protected","value":{"value":false}}],
                "childIds":[]
            })],
            4,
            10,
        );
        assert!(comp_pub);
        assert_eq!(root_pub.protection, FieldProtection::Public);

        // 4. Duplicate nodeId / unreachable / ignored / other frame / omitted childIds at any depth -> complete=false.
        let (_, _, comp_dup) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":[]}),
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":[]}),
            ],
            4,
            10,
        );
        assert!(!comp_dup);
        let (_, _, comp_unreach) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":[]}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"childIds":[]}),
            ],
            4,
            10,
        );
        assert!(!comp_unreach);
        let (_, _, comp_ignored) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":["2"]}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"ignored":true,"childIds":[]}),
            ],
            4,
            10,
        );
        assert!(!comp_ignored);
        let (_, _, comp_frame) = build_ax_tree(
            &[
                json!({"nodeId":"1","frameId":"main","role":{"value":"RootWebArea"},"childIds":["2"]}),
                json!({"nodeId":"2","frameId":"sub","role":{"value":"StaticText"},"childIds":[]}),
            ],
            4,
            10,
        );
        assert!(!comp_frame);
        // Omitted childIds at max_depth AND at shallow depths (depth 0 / depth 1 < max_depth=4) -> complete=false.
        let (_, _, comp_depth) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":["2"]}),
                json!({"nodeId":"2","role":{"value":"generic"}}),
            ],
            1,
            10,
        );
        assert!(!comp_depth);
        let (_, _, comp_shallow_root) = build_ax_tree(
            &[json!({"nodeId":"1","role":{"value":"RootWebArea"}})],
            4,
            10,
        );
        assert!(!comp_shallow_root);
        let (_, _, comp_shallow_child) = build_ax_tree(
            &[
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"childIds":["2"]}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Hello"}}),
            ],
            4,
            10,
        );
        assert!(!comp_shallow_child);
    }

    #[test]
    fn read_exact_until_handles_partial_reads_deadline_and_eof() {
        use std::net::TcpListener;

        // 1. Slow 1-byte partial sends exceeding total deadline must time out.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            for _ in 0..20 {
                if s.write_all(b"x").is_err() {
                    break;
                }
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(15));
            }
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let mut buf = [0u8; 20];
        let deadline = Instant::now() + Duration::from_millis(60);
        let res = read_exact_until(&mut client, &mut buf, deadline);
        assert!(res.is_err(), "partial reads exceeding deadline must fail");
        let _ = server.join();

        // 2. Immediate peer close (Ok(0)) returns UnexpectedEof error promptly.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            let _ = s.write_all(b"ab");
            drop(s);
        });
        let mut client2 = TcpStream::connect(addr2).unwrap();
        let mut buf2 = [0u8; 8];
        let res2 = read_exact_until(
            &mut client2,
            &mut buf2,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(res2.is_err());
        assert!(res2.unwrap_err().to_string().contains("UnexpectedEof"));
        let _ = server2.join();
    }

    #[test]
    fn read_ui_tree_readonly_leaves_shared_idle_bindings_and_nodes_untouched() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_id = Arc::new(Mutex::new(None::<u64>));
        let seen_id_srv = Arc::clone(&seen_id);

        let server = std::thread::spawn(move || {
            // Connection 1: HTTP /json/list
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = s1.read(&mut req);
            let body = format!(
                r#"[{{"title":"MockPage","type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s1.write_all(resp.as_bytes()).unwrap();
            drop(s1);

            // Connection 2: WebSocket upgrade + Accessibility.getFullAXTree
            let (mut s2, _) = listener.accept().unwrap();
            let mut req2 = [0u8; 2048];
            let _ = s2.read(&mut req2);
            s2.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
            let mut hdr = [0u8; 2];
            s2.read_exact(&mut hdr).unwrap();
            let len_code = hdr[1] & 0x7f;
            let len = if len_code < 126 {
                usize::from(len_code)
            } else {
                let mut ext = [0u8; 2];
                s2.read_exact(&mut ext).unwrap();
                usize::from(u16::from_be_bytes(ext))
            };
            let mut mask = [0u8; 4];
            s2.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            s2.read_exact(&mut payload).unwrap();
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let cmd: Value = serde_json::from_slice(&payload).unwrap();
            *seen_id_srv.lock().unwrap() = cmd.get("id").and_then(Value::as_u64);

            let reply = json!({
                "id": cmd["id"],
                "result": {
                    "nodes": [
                        {"nodeId":"1","role":{"value":"RootWebArea"},"childIds":["2"]},
                        {"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Loaded"},"childIds":[]}
                    ]
                }
            })
            .to_string();
            let bytes = reply.as_bytes();
            let mut frame = vec![0x81];
            if bytes.len() < 126 {
                frame.push(bytes.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(bytes);
            s2.write_all(&frame).unwrap();
        });

        let cdp = CdpBackend::new();
        cdp.register_endpoint(CdpEndpointConfig {
            endpoint_id: "ep1".into(),
            host: "127.0.0.1".into(),
            port,
            matched_apps: vec!["chrome.exe".into()],
            title_filter: None,
        })
        .unwrap();
        let wid = WindowId::new(42, 1, 2);
        let win = WindowInfo {
            window_id: wid,
            canonical_id: wid.canonical(),
            hwnd: 42,
            pid: 1,
            process_start_time_100ns: 2,
            app_name: "chrome.exe".into(),
            title: "MockPage - Google Chrome".into(),
            class_name: "Chrome_WidgetWin_1".into(),
            window_rect: RectI32::new(0, 0, 800, 600),
            client_rect: RectI32::new(0, 0, 800, 600),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![BackendKind::Cdp],
            is_elevated: Some(false),
        };

        let next_before = cdp.next_id.load(Ordering::Relaxed);
        let tree = cdp
            .read_ui_tree_readonly(&win, 4, 32, Instant::now() + Duration::from_secs(2))
            .unwrap();
        server.join().unwrap();

        assert!(tree.complete);
        assert_eq!(*seen_id.lock().unwrap(), Some(1));
        assert_eq!(cdp.next_id.load(Ordering::Relaxed), next_before);
        assert!(cdp.idle.lock().unwrap().is_empty());
        assert!(cdp.bindings.lock().unwrap().is_empty());
        assert!(cdp.nodes.lock().unwrap().is_empty());
    }
}
