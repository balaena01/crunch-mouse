//! Windows auto-discovered Chromium CDP hybrid backend (`DevToolsActivePort`).
//!
//! When a Chromium-family browser (Chrome, Edge, Brave, Vivaldi, Opera) has remote debugging
//! enabled via `chrome://inspect/#remote-debugging`, Chromium writes a `DevToolsActivePort` file
//! into its standard `User Data` directory. `AutoChromeCdpBackend` discovers that file
//! automatically, connects over loopback browser WebSocket, matches the exact native window by
//! bounds (distinguishing multiple windows with identical titles), and dispatches web-content
//! input via CDP without stealing foreground focus.
//!
//! Actions outside the web content viewport (tab bar, address bar, browser chrome) or when
//! `DevToolsActivePort` is absent/unreachable/ambiguous return `CoreError::NoCompatibleBackend`
//! before any input is sent so `BackendSelector` falls back seamlessly to `Win32MessageBackend`.

use std::path::PathBuf;
use std::sync::Arc;

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, DispatchCheck, ExecutionOutcome,
    HeldInputRelease, InputAction, InputBackend, RectI32, WindowId, WindowInfo,
};
pub use crunch_mouse_runtime::browser_cdp::{
    map_client_point_to_cdp_css, match_browser_window_id, parse_devtools_active_port,
    read_devtools_active_port, BrowserCdpClient, BrowserWindowBounds, BrowserWindowCandidate,
    DevToolsActivePort,
};
pub use crunch_mouse_runtime::cdp::{validate_loopback_host, CdpBackend, CdpEndpointConfig};
use crunch_mouse_runtime::SideEffectProbe;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClientRect, IsWindowVisible,
};

use crate::runtime::Win32SideEffectProbe;
use crate::window_discovery::{
    get_dwm_extended_frame_bounds, get_window_class_name, u64_to_hwnd,
};

/// Returns true if `app_name` is a Chromium-family desktop browser on Windows.
pub fn is_chromium_browser_app(app_name: &str) -> bool {
    matches!(
        app_name.trim().to_ascii_lowercase().as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "brave.exe"
            | "vivaldi.exe"
            | "opera.exe"
            | "chromium.exe"
    )
}

/// Returns candidate `DevToolsActivePort` file paths prioritized for `app_name`.
pub fn devtools_active_port_candidates(app_name: &str) -> Vec<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    devtools_active_port_candidates_with_roots(
        app_name,
        local_app_data.as_deref(),
        app_data.as_deref(),
    )
}

fn devtools_active_port_candidates_with_roots(
    app_name: &str,
    local_app_data: Option<&std::path::Path>,
    app_data: Option<&std::path::Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push_local = |out: &mut Vec<PathBuf>, rel: &[&str]| {
        if let Some(root) = local_app_data {
            let mut p = root.to_path_buf();
            for seg in rel {
                p.push(seg);
            }
            out.push(p);
        }
    };
    let push_roaming = |out: &mut Vec<PathBuf>, rel: &[&str]| {
        if let Some(root) = app_data {
            let mut p = root.to_path_buf();
            for seg in rel {
                p.push(seg);
            }
            out.push(p);
        }
    };

    match app_name.trim().to_ascii_lowercase().as_str() {
        "chrome.exe" => {
            push_local(&mut out, &["Google", "Chrome", "User Data", "DevToolsActivePort"]);
            push_local(
                &mut out,
                &["Google", "Chrome Beta", "User Data", "DevToolsActivePort"],
            );
            push_local(
                &mut out,
                &["Google", "Chrome SxS", "User Data", "DevToolsActivePort"],
            );
            push_local(&mut out, &["Chromium", "User Data", "DevToolsActivePort"]);
        }
        "msedge.exe" => {
            push_local(
                &mut out,
                &["Microsoft", "Edge", "User Data", "DevToolsActivePort"],
            );
            push_local(
                &mut out,
                &["Microsoft", "Edge Beta", "User Data", "DevToolsActivePort"],
            );
            push_local(
                &mut out,
                &["Microsoft", "Edge SxS", "User Data", "DevToolsActivePort"],
            );
        }
        "brave.exe" => {
            push_local(
                &mut out,
                &[
                    "BraveSoftware",
                    "Brave-Browser",
                    "User Data",
                    "DevToolsActivePort",
                ],
            );
            push_local(
                &mut out,
                &[
                    "BraveSoftware",
                    "Brave-Browser-Beta",
                    "User Data",
                    "DevToolsActivePort",
                ],
            );
        }
        "vivaldi.exe" => {
            push_local(&mut out, &["Vivaldi", "User Data", "DevToolsActivePort"]);
        }
        "opera.exe" => {
            push_roaming(
                &mut out,
                &["Opera Software", "Opera Stable", "DevToolsActivePort"],
            );
        }
        "chromium.exe" => {
            push_local(&mut out, &["Chromium", "User Data", "DevToolsActivePort"]);
            push_local(&mut out, &["Google", "Chrome", "User Data", "DevToolsActivePort"]);
        }
        _ => {}
    }
    out
}

/// Locates the visible `Chrome_RenderWidgetHostHWND` child window inside `root_hwnd` and returns
/// its rectangle relative to `window_client_rect` (physical pixels).
pub fn find_chromium_content_rect(root_hwnd: HWND, window_client_rect: RectI32) -> Option<RectI32> {
    if root_hwnd.0.is_null() || window_client_rect.is_empty() {
        return None;
    }

    let mut children: Vec<HWND> = Vec::new();
    let ptr = &mut children as *mut Vec<HWND> as isize;
    let _ = unsafe { EnumChildWindows(root_hwnd, Some(enum_render_widget_proc), LPARAM(ptr)) };

    let mut best: Option<(i64, RectI32)> = None;
    for child in children {
        if !unsafe { IsWindowVisible(child) }.as_bool() {
            continue;
        }
        let mut cr = RECT::default();
        if unsafe { GetClientRect(child, &mut cr) }.is_err() {
            continue;
        }
        let mut tl = POINT {
            x: cr.left,
            y: cr.top,
        };
        let mut br = POINT {
            x: cr.right,
            y: cr.bottom,
        };
        if !unsafe { ClientToScreen(child, &mut tl) }.as_bool()
            || !unsafe { ClientToScreen(child, &mut br) }.as_bool()
        {
            continue;
        }
        let screen_rect = RectI32::new(tl.x, tl.y, br.x, br.y);
        let Some(clipped) = window_client_rect.intersect(&screen_rect) else {
            continue;
        };
        if clipped.is_empty() {
            continue;
        }
        let rel = RectI32::new(
            clipped.left - window_client_rect.left,
            clipped.top - window_client_rect.top,
            clipped.right - window_client_rect.left,
            clipped.bottom - window_client_rect.top,
        );
        let area = i64::from(rel.width()) * i64::from(rel.height());
        if best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, rel));
        }
    }

    best.map(|(_, r)| r)
}

unsafe extern "system" fn enum_render_widget_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let class_name = get_window_class_name(hwnd);
    if class_name == "Chrome_RenderWidgetHostHWND" {
        let list = &mut *(lparam.0 as *mut Vec<HWND>);
        list.push(hwnd);
    }
    BOOL(1)
}

/// Auto-discovered hybrid Chromium CDP backend for everyday Chrome/Edge/Brave windows on Windows.
#[derive(Clone)]
pub struct AutoChromeCdpBackend {
    client: Arc<BrowserCdpClient>,
    probe: Arc<dyn SideEffectProbe>,
    override_active_port_paths: Option<Vec<PathBuf>>,
    override_content_rect: Option<RectI32>,
}

impl Default for AutoChromeCdpBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoChromeCdpBackend {
    pub fn new() -> Self {
        Self {
            client: Arc::new(BrowserCdpClient::new()),
            probe: Arc::new(Win32SideEffectProbe),
            override_active_port_paths: None,
            override_content_rect: None,
        }
    }

    /// Test/custom constructor allowing explicit `DevToolsActivePort` paths, content rect, and probe.
    pub fn with_overrides(
        active_port_paths: Vec<PathBuf>,
        content_rect: Option<RectI32>,
        probe: Arc<dyn SideEffectProbe>,
    ) -> Self {
        Self {
            client: Arc::new(BrowserCdpClient::new()),
            probe,
            override_active_port_paths: Some(active_port_paths),
            override_content_rect: content_rect,
        }
    }

    pub fn forget_window(&self, window_id: WindowId) {
        self.client.forget_window(window_id);
    }

    pub fn release_held(&self, window: &WindowInfo, release: &HeldInputRelease) {
        self.client.release_held(window, release);
    }

    fn discover_active_ports(&self, app_name: &str) -> Vec<DevToolsActivePort> {
        let paths = match &self.override_active_port_paths {
            Some(p) => p.clone(),
            None => devtools_active_port_candidates(app_name),
        };
        let mut found = Vec::new();
        for path in paths {
            if let Some(ap) = read_devtools_active_port(&path) {
                if !found.contains(&ap) {
                    found.push(ap);
                }
            }
        }
        found
    }

    fn resolve_content_rect(&self, window: &WindowInfo) -> Option<RectI32> {
        if let Some(r) = self.override_content_rect {
            return Some(r);
        }
        find_chromium_content_rect(u64_to_hwnd(window.hwnd), window.client_rect)
    }
}

impl InputBackend for AutoChromeCdpBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Cdp
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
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
            ],
            non_interfering: true,
            supports_background_window: true,
            supports_unicode_text: true,
            notes: vec![
                "Auto-discovered Chromium DevToolsActivePort browser-WS CDP hybrid backend (zero focus theft inside web content; automatic Win32Message fallback outside content or when remote debugging is off)".into(),
            ],
        }
    }

    fn is_compatible(&self, window: &WindowInfo, action: &InputAction) -> bool {
        is_chromium_browser_app(&window.app_name)
            && !matches!(action, InputAction::InvokeElement { .. })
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
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        if !self.is_compatible(window, action) {
            return Err(CoreError::NoCompatibleBackend {
                reason: "not a supported Chromium browser action".into(),
            });
        }

        let active_ports = self.discover_active_ports(&window.app_name);
        if active_ports.is_empty() {
            return Err(CoreError::NoCompatibleBackend {
                reason: "no DevToolsActivePort found for Chromium browser".into(),
            });
        }

        let Some(content_in_client) = self.resolve_content_rect(window) else {
            return Err(CoreError::NoCompatibleBackend {
                reason: "Chromium web content child window (Chrome_RenderWidgetHostHWND) not found"
                    .into(),
            });
        };

        let extended_bounds = if self.override_content_rect.is_some() {
            None
        } else {
            get_dwm_extended_frame_bounds(u64_to_hwnd(window.hwnd))
        };

        let mut last_no_match = None;
        for ap in &active_ports {
            match self.client.execute_on_content(
                ap,
                window,
                extended_bounds,
                content_in_client,
                action,
                check,
                self.probe.as_ref(),
            ) {
                Ok(outcome) => return Ok(outcome),
                Err(err @ CoreError::NoCompatibleBackend { .. }) => {
                    last_no_match = Some(err);
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_no_match.unwrap_or_else(|| CoreError::NoCompatibleBackend {
            reason: "no DevToolsActivePort matched target Chromium window".into(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devtools_active_port_candidates_prioritize_matching_browser() {
        let local = PathBuf::from(r"C:\Users\Test\AppData\Local");
        let roaming = PathBuf::from(r"C:\Users\Test\AppData\Roaming");

        let chrome = devtools_active_port_candidates_with_roots(
            "chrome.exe",
            Some(&local),
            Some(&roaming),
        );
        assert_eq!(
            chrome[0],
            local.join("Google").join("Chrome").join("User Data").join("DevToolsActivePort")
        );
        assert!(chrome.len() >= 3);

        let edge = devtools_active_port_candidates_with_roots(
            "msedge.exe",
            Some(&local),
            Some(&roaming),
        );
        assert_eq!(
            edge[0],
            local.join("Microsoft").join("Edge").join("User Data").join("DevToolsActivePort")
        );

        let brave = devtools_active_port_candidates_with_roots(
            "brave.exe",
            Some(&local),
            Some(&roaming),
        );
        assert_eq!(
            brave[0],
            local
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("User Data")
                .join("DevToolsActivePort")
        );

        assert!(devtools_active_port_candidates_with_roots(
            "notepad.exe",
            Some(&local),
            Some(&roaming),
        )
        .is_empty());
    }

    #[test]
    fn auto_chrome_cdp_falls_back_to_win32_message_on_missing_file_or_outside_content() {
        use crunch_mouse_core::{
            BackendSelector, MouseButton, OperationMode, SideEffectReport, VerificationStatus,
        };
        use crunch_mouse_runtime::NoopSideEffectProbe;

        struct MockWin32Fallback;
        impl InputBackend for MockWin32Fallback {
            fn kind(&self) -> BackendKind {
                BackendKind::Win32Message
            }
            fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
                BackendCapabilities {
                    kind: BackendKind::Win32Message,
                    supported_ops: vec![AllowedOp::Click, AllowedOp::Move],
                    non_interfering: true,
                    supports_background_window: true,
                    supports_unicode_text: true,
                    notes: vec![],
                }
            }
            fn execute(
                &self,
                _window: &WindowInfo,
                _action: &InputAction,
            ) -> Result<ExecutionOutcome, CoreError> {
                Ok(ExecutionOutcome {
                    backend: BackendKind::Win32Message,
                    dispatched: true,
                    verification: VerificationStatus::Verified {
                        evidence: "win32_fallback".into(),
                    },
                    side_effects: SideEffectReport {
                        dispatched_to_target: true,
                        may_have_executed: true,
                        ..Default::default()
                    },
                    latency_ms: 0.1,
                    diff: None,
                })
            }
        }

        let wid = WindowId::new(0xC001, 555, 77_000);
        let chrome_win = WindowInfo {
            window_id: wid,
            canonical_id: wid.canonical(),
            hwnd: wid.hwnd,
            pid: wid.pid,
            process_start_time_100ns: wid.process_start_time_100ns,
            app_name: "chrome.exe".into(),
            title: "Aim Trainer - Google Chrome".into(),
            class_name: "Chrome_WidgetWin_1".into(),
            window_rect: RectI32::new(100, 100, 900, 700),
            client_rect: RectI32::new(100, 100, 900, 700),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![BackendKind::Cdp, BackendKind::Win32Message],
            is_elevated: Some(false),
        };

        // 1. Missing DevToolsActivePort file -> seamlessly falls back to Win32Message.
        let missing_cdp = AutoChromeCdpBackend::with_overrides(
            vec![PathBuf::from(r"C:\nonexistent\DevToolsActivePort")],
            Some(RectI32::new(0, 90, 800, 600)),
            Arc::new(NoopSideEffectProbe),
        );
        let backends: Vec<Box<dyn InputBackend>> =
            vec![Box::new(missing_cdp), Box::new(MockWin32Fallback)];
        let out = BackendSelector::execute_with_fallback(
            &backends,
            OperationMode::StrictIsolated,
            &chrome_win,
            &InputAction::Click {
                x: 200,
                y: 200,
                button: MouseButton::Left,
            },
        )
        .unwrap();
        assert_eq!(out.backend, BackendKind::Win32Message);

        // 2. Click in tab/address bar (y = 20 < content top 90) -> falls back to Win32Message.
        let scratch_dir = std::env::var_os("CRUNCH_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let temp_port_file = scratch_dir.join(format!(
            "crunch-mouse-test-devtools-active-port-{}.txt",
            std::process::id()
        ));
        std::fs::write(&temp_port_file, "9222\n/devtools/browser/unused\n").unwrap();
        let outside_cdp = AutoChromeCdpBackend::with_overrides(
            vec![temp_port_file.clone()],
            Some(RectI32::new(0, 90, 800, 600)),
            Arc::new(NoopSideEffectProbe),
        );
        let backends2: Vec<Box<dyn InputBackend>> =
            vec![Box::new(outside_cdp), Box::new(MockWin32Fallback)];
        let out2 = BackendSelector::execute_with_fallback(
            &backends2,
            OperationMode::StrictIsolated,
            &chrome_win,
            &InputAction::Click {
                x: 200,
                y: 20,
                button: MouseButton::Left,
            },
        )
        .unwrap();
        let _ = std::fs::remove_file(&temp_port_file);
        assert_eq!(out2.backend, BackendKind::Win32Message);
    }
}
