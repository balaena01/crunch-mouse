//! Browser-level WebSocket CDP client for `DevToolsActivePort` auto-discovery.
//!
//! Connects to Chromium's loopback browser WebSocket (`ws://127.0.0.1:<port>/devtools/browser/...`)
//! exposed when the user enables `chrome://inspect/#remote-debugging`, matches target tabs
//! 1-to-1 against native window bounds (even when multiple windows share an identical title),
//! and dispatches non-interfering `Input.*` commands via flattened `Target.attachToTarget` sessions.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    BackendKind, CoreError, DispatchCheck, ExecutionOutcome, HeldInputRelease, InputAction,
    RectI32, SideEffectReport, VerificationStatus, WindowId, WindowInfo,
};
use serde_json::{json, Value};

use crate::cdp::{cdp_button, cdp_modifier_bits, WsClient};
use crate::platform::SideEffectProbe;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
const IO_TIMEOUT: Duration = Duration::from_millis(1500);
const FAILED_URL_COOLDOWN: Duration = Duration::from_secs(15);
const BOUNDS_TOLERANCE_DIP: f64 = 24.0;
const BINDING_TTL: Duration = Duration::from_secs(30);

/// Parsed `DevToolsActivePort` file (`<port>\n<ws_path>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevToolsActivePort {
    pub port: u16,
    pub ws_path: String,
}

impl DevToolsActivePort {
    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}{}", self.port, self.ws_path)
    }
}

/// Parses a Chromium `DevToolsActivePort` file body (`<port>\n<ws_path>`).
pub fn parse_devtools_active_port(content: &str) -> Option<DevToolsActivePort> {
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let port_str = lines.next()?;
    let ws_path = lines.next()?;
    let port: u16 = port_str.parse().ok().filter(|&p| p > 0)?;
    if !ws_path.starts_with('/')
        || ws_path.len() > 512
        || ws_path.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    Some(DevToolsActivePort {
        port,
        ws_path: ws_path.to_string(),
    })
}

/// Reads and parses a `DevToolsActivePort` file from disk.
pub fn read_devtools_active_port(path: &Path) -> Option<DevToolsActivePort> {
    let content = std::fs::read_to_string(path).ok()?;
    parse_devtools_active_port(&content)
}

/// Logical DIP bounds returned by CDP `Browser.getWindowForTarget`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserWindowBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub window_state: Option<String>,
}

impl BrowserWindowBounds {
    fn from_cdp_result(result: &Value) -> Option<(i64, Self)> {
        let window_id = result.get("windowId")?.as_i64()?;
        let b = result.get("bounds")?;
        let left = b.get("left")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
        let top = b.get("top")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
        let width = b.get("width")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
        let height = b
            .get("height")?
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())?;
        let window_state = b
            .get("windowState")
            .and_then(Value::as_str)
            .map(str::to_string);
        if width <= 0 || height <= 0 {
            return None;
        }
        Some((
            window_id,
            Self {
                left,
                top,
                width,
                height,
                window_state,
            },
        ))
    }

    fn max_edge_diff_dip(&self, phys_rect: RectI32, dpi: u32) -> f64 {
        let scale = f64::from(dpi.max(96)) / 96.0;
        let rl = f64::from(phys_rect.left) / scale;
        let rt = f64::from(phys_rect.top) / scale;
        let rw = f64::from(phys_rect.width()) / scale;
        let rh = f64::from(phys_rect.height()) / scale;
        let dl = (f64::from(self.left) - rl).abs();
        let dt = (f64::from(self.top) - rt).abs();
        let dw = (f64::from(self.width) - rw).abs();
        let dh = (f64::from(self.height) - rh).abs();
        dl.max(dt).max(dw).max(dh)
    }
}

/// Candidate browser window collected via `Target.getTargets` + `Browser.getWindowForTarget`.
#[derive(Debug, Clone)]
pub struct BrowserWindowCandidate {
    pub chrome_window_id: i64,
    pub bounds: BrowserWindowBounds,
    pub page_titles: Vec<String>,
}

/// Matches a native window (`window_rect` / optional DWM `extended_bounds` + `dpi`) against
/// Chromium browser windows returned by `Browser.getWindowForTarget`.
///
/// Returns `Some(chrome_window_id)` only when a single Chromium window matches unambiguously.
pub fn match_browser_window_id(
    candidates: &[BrowserWindowCandidate],
    window_rect: RectI32,
    extended_bounds: Option<RectI32>,
    dpi: u32,
    window_title: &str,
) -> Option<i64> {
    if candidates.is_empty() || window_rect.is_empty() {
        return None;
    }

    let mut scored: Vec<(&BrowserWindowCandidate, f64)> = candidates
        .iter()
        .filter_map(|cand| {
            let mut err = cand.bounds.max_edge_diff_dip(window_rect, dpi);
            if let Some(ext) = extended_bounds.filter(|r| !r.is_empty()) {
                err = err.min(cand.bounds.max_edge_diff_dip(ext, dpi));
            }
            (err <= BOUNDS_TOLERANCE_DIP).then_some((cand, err))
        })
        .collect();

    if scored.is_empty() {
        return None;
    }
    if scored.len() == 1 {
        return Some(scored[0].0.chrome_window_id);
    }

    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    if scored[0].1 <= 8.0 && scored[1].1 >= scored[0].1 + 12.0 {
        return Some(scored[0].0.chrome_window_id);
    }

    // Multiple overlapping windows at the same bounds: narrow by page title only if unique.
    let norm_win_title = window_title.trim().to_ascii_lowercase();
    let title_hits: Vec<i64> = scored
        .iter()
        .filter(|(cand, _)| {
            cand.page_titles
                .iter()
                .any(|t| title_matches_window(&norm_win_title, t))
        })
        .map(|(cand, _)| cand.chrome_window_id)
        .collect();
    if title_hits.len() == 1 {
        return Some(title_hits[0]);
    }

    None
}

fn title_matches_window(norm_window_title: &str, page_title: &str) -> bool {
    let page = page_title.trim().to_ascii_lowercase();
    if page.is_empty() {
        return false;
    }
    norm_window_title == page
        || norm_window_title.strip_prefix(&page).is_some_and(|tail| {
            tail.starts_with(" - ") || tail.starts_with(" — ") || tail.starts_with(" – ")
        })
}

/// Maps a top-level client-relative physical pixel `(x, y)` into CDP viewport CSS pixels.
///
/// Returns `None` when `(x, y)` falls outside `content_in_client` (e.g. tab strip or address bar),
/// signaling the caller to fall back to `Win32MessageBackend`.
pub fn map_client_point_to_cdp_css(
    x: i32,
    y: i32,
    content_in_client: RectI32,
    css_size: Option<(f64, f64)>,
    dpi: u32,
) -> Option<(f64, f64)> {
    if content_in_client.is_empty()
        || x < content_in_client.left
        || x >= content_in_client.right
        || y < content_in_client.top
        || y >= content_in_client.bottom
    {
        return None;
    }
    let local_x = f64::from(x - content_in_client.left);
    let local_y = f64::from(y - content_in_client.top);

    if let Some((cw, ch)) = css_size {
        if cw.is_finite() && ch.is_finite() && cw > 0.0 && ch > 0.0 {
            let content_w = f64::from(content_in_client.width());
            let content_h = f64::from(content_in_client.height());
            let map_axis = |local: f64, phys_span: f64, css_span: f64| {
                let scaled = local * css_span / phys_span;
                if css_span < phys_span {
                    scaled.round().clamp(0.0, (css_span.ceil() - 1.0).max(0.0))
                } else {
                    scaled.clamp(0.0, (css_span - 0.5).max(0.0))
                }
            };
            return Some((
                map_axis(local_x, content_w, cw),
                map_axis(local_y, content_h, ch),
            ));
        }
    }

    let scale = f64::from(dpi.max(96)) / 96.0;
    Some(((local_x / scale).round(), (local_y / scale).round()))
}

fn action_points_within_content(action: &InputAction, content_in_client: RectI32) -> bool {
    let contains = |x: i32, y: i32| {
        !content_in_client.is_empty()
            && x >= content_in_client.left
            && x < content_in_client.right
            && y >= content_in_client.top
            && y < content_in_client.bottom
    };
    match action {
        InputAction::Move { x, y }
        | InputAction::Click { x, y, .. }
        | InputAction::DoubleClick { x, y, .. }
        | InputAction::MouseDown { x, y, .. }
        | InputAction::MouseUp { x, y, .. }
        | InputAction::Scroll { x, y, .. } => contains(*x, *y),
        InputAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            ..
        } => contains(*from_x, *from_y) && contains(*to_x, *to_y),
        InputAction::TypeText { .. }
        | InputAction::PressKey { .. }
        | InputAction::KeyDown { .. }
        | InputAction::KeyUp { .. } => !content_in_client.is_empty(),
        InputAction::InvokeElement { .. } => false,
    }
}

fn parse_layout_css_size(metrics: &Value) -> Option<(f64, f64)> {
    let view = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("cssLayoutViewport"))
        .or_else(|| metrics.get("layoutViewport"))?;
    let w = view.get("clientWidth")?.as_f64()?;
    let h = view.get("clientHeight")?.as_f64()?;
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some((w, h))
    } else {
        None
    }
}

#[derive(Clone)]
struct CachedTargetBinding {
    ws_url: String,
    window_rect: RectI32,
    client_rect: RectI32,
    content_in_client: RectI32,
    dpi: u32,
    title: String,
    target_id: String,
    session_id: String,
    css_size: Option<(f64, f64)>,
    bound_at: Instant,
}

impl CachedTargetBinding {
    fn matches(
        &self,
        ws_url: &str,
        window: &WindowInfo,
        content_in_client: RectI32,
    ) -> bool {
        self.ws_url == ws_url
            && self.window_rect == window.window_rect
            && self.client_rect == window.client_rect
            && self.content_in_client == content_in_client
            && self.dpi == window.dpi
            && self.title == window.title
            && self.bound_at.elapsed() < BINDING_TTL
    }
}

struct BrowserCdpState {
    ws: Option<(String, WsClient)>,
    bindings: HashMap<WindowId, CachedTargetBinding>,
    attached_sessions: HashMap<String, String>, // target_id -> session_id on current WS
    failed_until: HashMap<String, Instant>,
    next_id: u64,
}

impl BrowserCdpState {
    fn new() -> Self {
        Self {
            ws: None,
            bindings: HashMap::new(),
            attached_sessions: HashMap::new(),
            failed_until: HashMap::new(),
            next_id: 0,
        }
    }

    fn reset_connection(&mut self) {
        self.ws = None;
        self.bindings.clear();
        self.attached_sessions.clear();
    }

    fn is_in_cooldown(&mut self, ws_url: &str) -> bool {
        if let Some(&until) = self.failed_until.get(ws_url) {
            if Instant::now() < until {
                return true;
            }
            self.failed_until.remove(ws_url);
        }
        false
    }

    fn mark_failed(&mut self, ws_url: &str) {
        self.reset_connection();
        self.failed_until
            .insert(ws_url.to_string(), Instant::now() + FAILED_URL_COOLDOWN);
    }

    fn ensure_connected(&mut self, ws_url: &str) -> Result<(), String> {
        if self.ws.as_ref().is_some_and(|(u, _)| u == ws_url) {
            return Ok(());
        }
        self.reset_connection();
        let client = WsClient::connect_with_timeouts(
            ws_url,
            CONNECT_TIMEOUT,
            HANDSHAKE_TIMEOUT,
            IO_TIMEOUT,
        )
        .map_err(|e| e.to_string())?;
        self.ws = Some((ws_url.to_string(), client));
        Ok(())
    }

    fn send_cmd(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, SendCmdError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = json!(sid);
        }
        let ws = match self.ws.as_mut() {
            Some((_, ws)) => ws,
            None => return Err(SendCmdError::Transport("not connected".into())),
        };
        if let Err(e) = ws.send_text(&msg.to_string()) {
            self.reset_connection();
            return Err(SendCmdError::Transport(e.to_string()));
        }

        let mut detached_sessions: HashSet<String> = HashSet::new();
        for _ in 0..512 {
            let text = match self.ws.as_mut().unwrap().1.read_text() {
                Ok(t) => t,
                Err(e) => {
                    self.reset_connection();
                    return Err(SendCmdError::Transport(e.to_string()));
                }
            };
            let val: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if !detached_sessions.is_empty() {
                    self.evict_detached(&detached_sessions);
                }
                if let Some(err) = val.get("error") {
                    return Err(SendCmdError::Protocol(err.to_string()));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
            if val.get("method").and_then(Value::as_str) == Some("Target.detachedFromTarget") {
                if let Some(sid) = val.pointer("/params/sessionId").and_then(Value::as_str) {
                    detached_sessions.insert(sid.to_string());
                }
            }
        }
        self.reset_connection();
        Err(SendCmdError::Transport(format!(
            "CDP response timeout for '{method}'"
        )))
    }

    fn evict_detached(&mut self, detached: &HashSet<String>) {
        self.bindings
            .retain(|_, b| !detached.contains(&b.session_id));
        self.attached_sessions
            .retain(|_, sid| !detached.contains(sid));
    }

    fn attach_target(&mut self, target_id: &str) -> Result<String, SendCmdError> {
        if let Some(existing) = self.attached_sessions.get(target_id) {
            return Ok(existing.clone());
        }
        let res = self.send_cmd(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )?;
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| SendCmdError::Protocol("missing sessionId in attachToTarget".into()))?;
        self.attached_sessions
            .insert(target_id.to_string(), sid.clone());
        Ok(sid)
    }

    fn resolve_binding(
        &mut self,
        ws_url: &str,
        window: &WindowInfo,
        extended_bounds: Option<RectI32>,
        content_in_client: RectI32,
    ) -> Result<CachedTargetBinding, ResolveFailure> {
        if let Some(cached) = self.bindings.get(&window.window_id) {
            if cached.matches(ws_url, window, content_in_client)
                && self.ws.as_ref().is_some_and(|(u, _)| u == ws_url)
            {
                return Ok(cached.clone());
            }
        }

        self.ensure_connected(ws_url)
            .map_err(ResolveFailure::Connection)?;

        let targets_res = match self.send_cmd(None, "Target.getTargets", json!({})) {
            Ok(v) => v,
            Err(SendCmdError::Transport(e)) => return Err(ResolveFailure::Connection(e)),
            Err(SendCmdError::Protocol(e)) => return Err(ResolveFailure::Connection(e)),
        };

        let Some(infos) = targets_res.get("targetInfos").and_then(Value::as_array) else {
            return Err(ResolveFailure::NoMatch("missing targetInfos".into()));
        };

        struct PageTarget {
            target_id: String,
            title: String,
        }

        let mut by_chrome_window: HashMap<i64, (BrowserWindowBounds, Vec<PageTarget>)> =
            HashMap::new();

        for info in infos {
            if info.get("type").and_then(Value::as_str) != Some("page") {
                continue;
            }
            let Some(target_id) = info.get("targetId").and_then(Value::as_str) else {
                continue;
            };
            let title = info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();

            let win_res = match self.send_cmd(
                None,
                "Browser.getWindowForTarget",
                json!({ "targetId": target_id }),
            ) {
                Ok(v) => v,
                Err(SendCmdError::Transport(e)) => return Err(ResolveFailure::Connection(e)),
                Err(SendCmdError::Protocol(_)) => continue,
            };
            let Some((chrome_wid, bounds)) = BrowserWindowBounds::from_cdp_result(&win_res) else {
                continue;
            };
            by_chrome_window
                .entry(chrome_wid)
                .or_insert_with(|| (bounds, Vec::new()))
                .1
                .push(PageTarget {
                    target_id: target_id.to_string(),
                    title,
                });
        }

        let candidates: Vec<BrowserWindowCandidate> = by_chrome_window
            .iter()
            .map(|(&chrome_window_id, (bounds, pages))| BrowserWindowCandidate {
                chrome_window_id,
                bounds: bounds.clone(),
                page_titles: pages.iter().map(|p| p.title.clone()).collect(),
            })
            .collect();

        let Some(matched_chrome_wid) = match_browser_window_id(
            &candidates,
            window.window_rect,
            extended_bounds,
            window.dpi,
            &window.title,
        ) else {
            return Err(ResolveFailure::NoMatch(
                "no unique Chromium window matched bounds".into(),
            ));
        };

        let (_, pages) = by_chrome_window
            .remove(&matched_chrome_wid)
            .ok_or_else(|| ResolveFailure::NoMatch("matched window disappeared".into()))?;
        if pages.is_empty() {
            return Err(ResolveFailure::NoMatch("no page targets in window".into()));
        }

        let (chosen_target_id, chosen_session_id) = if pages.len() == 1 {
            let tid = pages[0].target_id.clone();
            let sid = self
                .attach_target(&tid)
                .map_err(|e| ResolveFailure::NoMatch(format!("attachToTarget failed: {e:?}")))?;
            (tid, sid)
        } else {
            // Multiple tabs in the same Chrome window: check `document.visibilityState === "visible"`.
            let mut visible_tabs: Vec<(String, String, String)> = Vec::new();
            for page in &pages {
                let sid = match self.attach_target(&page.target_id) {
                    Ok(s) => s,
                    Err(SendCmdError::Transport(e)) => return Err(ResolveFailure::Connection(e)),
                    Err(SendCmdError::Protocol(_)) => continue,
                };
                let vis = match self.send_cmd(
                    Some(&sid),
                    "Runtime.evaluate",
                    json!({
                        "expression": "document.visibilityState",
                        "returnByValue": true
                    }),
                ) {
                    Ok(v) => v,
                    Err(SendCmdError::Transport(e)) => return Err(ResolveFailure::Connection(e)),
                    Err(SendCmdError::Protocol(_)) => continue,
                };
                if vis.pointer("/result/value").and_then(Value::as_str) == Some("visible") {
                    visible_tabs.push((page.target_id.clone(), sid, page.title.clone()));
                }
            }
            if visible_tabs.len() == 1 {
                let (tid, sid, _) = visible_tabs.remove(0);
                (tid, sid)
            } else {
                let norm_win_title = window.title.trim().to_ascii_lowercase();
                let mut title_matched: Vec<(String, String)> = visible_tabs
                    .into_iter()
                    .filter(|(_, _, t)| title_matches_window(&norm_win_title, t))
                    .map(|(tid, sid, _)| (tid, sid))
                    .collect();
                if title_matched.len() == 1 {
                    title_matched.remove(0)
                } else {
                    return Err(ResolveFailure::NoMatch(
                        "ambiguous active tab in multi-tab Chromium window".into(),
                    ));
                }
            }
        };

        let css_size = match self.send_cmd(
            Some(&chosen_session_id),
            "Page.getLayoutMetrics",
            json!({}),
        ) {
            Ok(metrics) => parse_layout_css_size(&metrics),
            Err(SendCmdError::Transport(e)) => return Err(ResolveFailure::Connection(e)),
            Err(SendCmdError::Protocol(_)) => None,
        };

        let binding = CachedTargetBinding {
            ws_url: ws_url.to_string(),
            window_rect: window.window_rect,
            client_rect: window.client_rect,
            content_in_client,
            dpi: window.dpi,
            title: window.title.clone(),
            target_id: chosen_target_id,
            session_id: chosen_session_id,
            css_size,
            bound_at: Instant::now(),
        };
        self.bindings.insert(window.window_id, binding.clone());
        Ok(binding)
    }
}

#[derive(Debug)]
enum SendCmdError {
    Transport(String),
    Protocol(String),
}

#[derive(Debug)]
enum DispatchErr {
    Cmd(SendCmdError),
    Cancelled(CoreError),
}

impl From<SendCmdError> for DispatchErr {
    fn from(e: SendCmdError) -> Self {
        Self::Cmd(e)
    }
}

enum ResolveFailure {
    Connection(String),
    NoMatch(String),
}

/// Thread-safe reusable browser-level CDP client for hybrid Chromium automation.
pub struct BrowserCdpClient {
    state: Mutex<BrowserCdpState>,
}

impl Default for BrowserCdpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserCdpClient {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(BrowserCdpState::new()),
        }
    }

    pub fn forget_window(&self, window_id: WindowId) {
        if let Ok(mut st) = self.state.lock() {
            st.bindings.remove(&window_id);
        }
    }

    /// Dispatches `action` via Chromium's browser-level CDP WebSocket when `action` falls inside
    /// `content_in_client` and the window matches a Chromium target unambiguously.
    ///
    /// Returns `Err(CoreError::NoCompatibleBackend)` BEFORE sending any input if the action is
    /// outside the web content area, `DevToolsActivePort` is unreachable/rejected, or target
    /// matching is ambiguous — allowing `BackendSelector` to fall back cleanly to Win32Message.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_on_content(
        &self,
        active_port: &DevToolsActivePort,
        window: &WindowInfo,
        extended_bounds: Option<RectI32>,
        content_in_client: RectI32,
        action: &InputAction,
        check: &DispatchCheck<'_>,
        probe: &dyn SideEffectProbe,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        if !action_points_within_content(action, content_in_client) {
            return Err(CoreError::NoCompatibleBackend {
                reason: "action coordinates are outside Chromium web content area".into(),
            });
        }

        let ws_url = active_port.ws_url();
        let start = Instant::now();
        let before_fg = probe.foreground_window();

        let mut st = self
            .state
            .lock()
            .map_err(|_| CoreError::NoCompatibleBackend {
                reason: "browser CDP state lock poisoned".into(),
            })?;

        if st.is_in_cooldown(&ws_url) {
            return Err(CoreError::NoCompatibleBackend {
                reason: "browser CDP endpoint in failure cooldown".into(),
            });
        }

        let binding = match st.resolve_binding(&ws_url, window, extended_bounds, content_in_client)
        {
            Ok(b) => b,
            Err(ResolveFailure::Connection(reason)) => {
                st.mark_failed(&ws_url);
                return Err(CoreError::NoCompatibleBackend {
                    reason: format!("browser CDP unavailable: {reason}"),
                });
            }
            Err(ResolveFailure::NoMatch(reason)) => {
                return Err(CoreError::NoCompatibleBackend { reason });
            }
        };

        // Try dispatching using the resolved session. If a cached session was detached on the very
        // first command before any input executed, invalidate and retry resolution once.
        let mut dispatched_any = false;
        let dispatch_result = self.dispatch_on_session(
            &mut st,
            &binding,
            window,
            action,
            check,
            &mut dispatched_any,
        );

        let final_result = match dispatch_result {
            Ok(()) => Ok(()),
            Err(DispatchErr::Cmd(SendCmdError::Protocol(_))) if !dispatched_any => {
                st.bindings.remove(&window.window_id);
                st.attached_sessions.remove(&binding.target_id);
                match st.resolve_binding(&ws_url, window, extended_bounds, content_in_client) {
                    Ok(fresh) => self.dispatch_on_session(
                        &mut st,
                        &fresh,
                        window,
                        action,
                        check,
                        &mut dispatched_any,
                    ),
                    Err(ResolveFailure::Connection(reason)) => {
                        st.mark_failed(&ws_url);
                        return Err(CoreError::NoCompatibleBackend {
                            reason: format!("browser CDP re-connect failed: {reason}"),
                        });
                    }
                    Err(ResolveFailure::NoMatch(reason)) => {
                        return Err(CoreError::NoCompatibleBackend { reason });
                    }
                }
            }
            Err(e) => Err(e),
        };

        if let Err(err) = final_result {
            if let DispatchErr::Cancelled(core_err) = err {
                if dispatched_any {
                    st.reset_connection();
                }
                return Err(core_err);
            }
            if !dispatched_any {
                if matches!(err, DispatchErr::Cmd(SendCmdError::Transport(_))) {
                    st.mark_failed(&ws_url);
                }
                return Err(CoreError::NoCompatibleBackend {
                    reason: format!("browser CDP pre-dispatch failure: {err:?}"),
                });
            }
            st.reset_connection();
            return Err(CoreError::BackendExecutionFailed {
                backend: "cdp".into(),
                message: format!("browser CDP mid-dispatch failure: {err:?}"),
            });
        }

        let after_fg = probe.foreground_window();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(ExecutionOutcome {
            backend: BackendKind::Cdp,
            dispatched: true,
            verification: VerificationStatus::Unverified {
                reason: "CDP accepted input via browser session. Result not checked. / CDP ブラウザセッションが入力を受け付けました。結果は未確認です。".into(),
            },
            side_effects: SideEffectReport {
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

    fn dispatch_on_session(
        &self,
        st: &mut BrowserCdpState,
        binding: &CachedTargetBinding,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
        dispatched_any: &mut bool,
    ) -> Result<(), DispatchErr> {
        let sid = binding.session_id.as_str();
        let mut send_mouse = |st: &mut BrowserCdpState,
                              event: &str,
                              x: i32,
                              y: i32,
                              mut extra: Value|
         -> Result<(), DispatchErr> {
            if event != "mouseReleased" {
                check().map_err(DispatchErr::Cancelled)?;
            }
            let Some((cx, cy)) = map_client_point_to_cdp_css(
                x,
                y,
                binding.content_in_client,
                binding.css_size,
                window.dpi,
            ) else {
                return Err(DispatchErr::Cmd(SendCmdError::Protocol(
                    "point outside content area".into(),
                )));
            };
            extra["type"] = json!(event);
            extra["x"] = json!(cx);
            extra["y"] = json!(cy);
            let res = st.send_cmd(Some(sid), "Input.dispatchMouseEvent", extra);
            if res.is_ok() || matches!(res, Err(SendCmdError::Transport(_))) {
                *dispatched_any = true;
            }
            res.map(|_| ()).map_err(DispatchErr::Cmd)
        };

        check().map_err(DispatchErr::Cancelled)?;

        match action {
            InputAction::Move { x, y } => send_mouse(st, "mouseMoved", *x, *y, json!({}))?,
            InputAction::Click { x, y, button } | InputAction::DoubleClick { x, y, button } => {
                send_mouse(st, "mouseMoved", *x, *y, json!({}))?;
                let count = if matches!(action, InputAction::DoubleClick { .. }) {
                    2
                } else {
                    1
                };
                for click in 1..=count {
                    let params = json!({ "button": cdp_button(*button), "clickCount": click });
                    send_mouse(st, "mousePressed", *x, *y, params.clone())?;
                    send_mouse(st, "mouseReleased", *x, *y, params)?;
                }
            }
            InputAction::MouseDown { x, y, button } | InputAction::MouseUp { x, y, button } => {
                let event = if matches!(action, InputAction::MouseDown { .. }) {
                    "mousePressed"
                } else {
                    "mouseReleased"
                };
                send_mouse(
                    st,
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
                send_mouse(st, "mouseMoved", *from_x, *from_y, json!({}))?;
                send_mouse(st, "mousePressed", *from_x, *from_y, params.clone())?;
                let mut last = (*from_x, *from_y);
                let mut motion_err = None;
                for step in 1..=n {
                    let t = f64::from(step) / f64::from(n);
                    let x = (f64::from(*from_x) * (1.0 - t) + f64::from(*to_x) * t).round() as i32;
                    let y = (f64::from(*from_y) * (1.0 - t) + f64::from(*to_y) * t).round() as i32;
                    if let Err(e) = send_mouse(
                        st,
                        "mouseMoved",
                        x,
                        y,
                        json!({ "button": cdp_button(*button) }),
                    ) {
                        motion_err = Some(e);
                        break;
                    }
                    last = (x, y);
                }
                let release_res = send_mouse(st, "mouseReleased", last.0, last.1, params);
                if let Some(e) = motion_err {
                    return Err(e);
                }
                release_res?;
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                send_mouse(
                    st,
                    "mouseWheel",
                    *x,
                    *y,
                    json!({ "deltaX": delta_x, "deltaY": delta_y }),
                )?;
            }
            InputAction::TypeText { text, .. } => {
                let res = st.send_cmd(Some(sid), "Input.insertText", json!({ "text": text }));
                if res.is_ok() || matches!(res, Err(SendCmdError::Transport(_))) {
                    *dispatched_any = true;
                }
                res?;
            }
            InputAction::PressKey { key, modifiers } => {
                let mods = cdp_modifier_bits(modifiers);
                let res = st.send_cmd(
                    Some(sid),
                    "Input.dispatchKeyEvent",
                    json!({ "type": "rawKeyDown", "key": key, "modifiers": mods }),
                );
                if res.is_ok() || matches!(res, Err(SendCmdError::Transport(_))) {
                    *dispatched_any = true;
                }
                res?;
                st.send_cmd(
                    Some(sid),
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
                let res = st.send_cmd(
                    Some(sid),
                    "Input.dispatchKeyEvent",
                    json!({ "type": event, "key": key }),
                );
                if res.is_ok() || matches!(res, Err(SendCmdError::Transport(_))) {
                    *dispatched_any = true;
                }
                res?;
            }
            InputAction::InvokeElement { .. } => {
                return Err(DispatchErr::Cmd(SendCmdError::Protocol(
                    "InvokeElement not handled".into(),
                )));
            }
        }
        Ok(())
    }

    /// Releases any held mouse buttons or keys on an already-bound browser CDP session.
    pub fn release_held(&self, window: &WindowInfo, release: &HeldInputRelease) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let Some(binding) = st.bindings.get(&window.window_id).cloned() else {
            return;
        };
        if !st.ws.as_ref().is_some_and(|(u, _)| u == &binding.ws_url) {
            return;
        }
        let client_x = release.position.x.saturating_sub(window.client_rect.left);
        let client_y = release.position.y.saturating_sub(window.client_rect.top);
        if let Some((cx, cy)) = map_client_point_to_cdp_css(
            client_x,
            client_y,
            binding.content_in_client,
            binding.css_size,
            window.dpi,
        ) {
            for &button in release.pressed_buttons.iter().rev() {
                let _ = st.send_cmd(
                    Some(&binding.session_id),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": cx,
                        "y": cy,
                        "button": cdp_button(button),
                        "clickCount": 1
                    }),
                );
            }
        }
        for key in release.held_keys.iter().rev() {
            let _ = st.send_cmd(
                Some(&binding.session_id),
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key }),
            );
        }
    }
}
