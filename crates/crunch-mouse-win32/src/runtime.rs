use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crunch_mouse_core::{
    CaptureResult, CaptureTarget, CoreError, DialogInfo, DialogInheritancePolicy, HeldInputRelease,
    HumanActivitySample, InputBackend, MonitorInfo, PointI32, RectI32, UiTreeSnapshot, WindowId,
    WindowInfo,
};
pub use crunch_mouse_runtime::{ConfigurableBackend, MouseRuntime, RuntimeConfig};
use crunch_mouse_runtime::{
    CaptureOptions, HotkeyConfig, HotkeyHost, OverlayHost, PlatformBackend, PlatformCapabilities,
    SideEffectProbe,
};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::capture_pool::WgcSessionPool;
use crate::dialog::discover_owned_dialogs;
use crate::dpi::{init_dpi_awareness, list_monitors, monitor_for_window};
use crate::hotkey::EmergencyStopHotkey;
use crate::human_monitor::sample_human_activity;
use crate::overlay::OverlayManager;
use crate::uia::UiAutomationBackend;
use crate::win32_input::Win32MessageBackend;
use crate::window_discovery::{
    enumerate_windows, get_foreground_hwnd, get_physical_cursor_pos, resolve_window_id, u64_to_hwnd,
};

/// Win32 implementation of `SideEffectProbe` for verifying zero physical-cursor / focus side effects.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32SideEffectProbe;

impl SideEffectProbe for Win32SideEffectProbe {
    fn physical_cursor_pos(&self) -> Option<PointI32> {
        Some(get_physical_cursor_pos())
    }

    fn foreground_window(&self) -> Option<u64> {
        let fg = get_foreground_hwnd();
        if fg == 0 {
            None
        } else {
            Some(fg)
        }
    }
}

/// Native Windows Win32 / WinRT / COM implementation of `PlatformBackend`.
pub struct Win32Backend {
    capture_pool: Arc<WgcSessionPool>,
}

impl Win32Backend {
    pub fn new(wgc_pool_max_sessions: usize, wgc_pool_idle_ttl: Duration) -> Self {
        Self {
            capture_pool: Arc::new(WgcSessionPool::new(
                wgc_pool_max_sessions,
                wgc_pool_idle_ttl,
            )),
        }
    }

    pub fn from_config(config: &RuntimeConfig) -> Self {
        Self::new(
            config.wgc_pool_max_sessions,
            Duration::from_secs(config.wgc_pool_idle_ttl_secs),
        )
    }
}

impl Default for Win32Backend {
    fn default() -> Self {
        let cfg = RuntimeConfig::default();
        Self::from_config(&cfg)
    }
}

// A missing foreground can also be a transient activation change on the input
// desktop. The target thread's local active window cannot resolve that ambiguity.
fn confirmed_background(
    target: u64,
    mut foreground: impl FnMut() -> u64,
    active_and_focus: impl FnOnce(u64) -> Option<(u64, u64)>,
    is_child: impl Fn(u64) -> bool,
) -> bool {
    let before = foreground();
    if target == 0 || before == 0 || before == target {
        return false;
    }
    let Some((active, focus)) = active_and_focus(before) else {
        return false;
    };
    active == before
        && focus != 0
        && focus != target
        && !is_child(active)
        && !is_child(focus)
        && foreground() == before
}

impl PlatformBackend for Win32Backend {
    fn platform_name(&self) -> &'static str {
        "windows"
    }

    fn environment_report(&self) -> crunch_mouse_runtime::EnvironmentReport {
        let mut report = crunch_mouse_runtime::EnvironmentReport::new("windows");
        report.session = "win32".into();
        report.guidance.push("Check UI Automation, integrity level and protected content per target. / UI Automation・権限レベル・保護状態は対象ごとに確認してください。".into());
        report
    }

    fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: "windows".into(),
            supports_native_strict_isolated: true,
            supports_virtual_display_isolation: false,
            supports_overlay: true,
            supports_global_hotkey: true,
            supports_human_monitor: true,
            notes: vec![
                "Native STRICT_ISOLATED via PostMessageW, UI Automation, WGC/PrintWindow, and layered click-through overlay".into(),
            ],
        }
    }

    fn init(&self) {
        init_dpi_awareness();
    }

    fn side_effect_probe(&self) -> Arc<dyn SideEffectProbe> {
        Arc::new(Win32SideEffectProbe)
    }

    fn is_background_target(&self, id: WindowId) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetGUIThreadInfo, GetWindowThreadProcessId, IsChild, GUITHREADINFO,
        };

        use crate::window_discovery::hwnd_to_u64;

        confirmed_background(
            id.hwnd,
            get_foreground_hwnd,
            |foreground| {
                let tid = unsafe { GetWindowThreadProcessId(u64_to_hwnd(foreground), None) };
                let mut gui = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if tid == 0 || unsafe { GetGUIThreadInfo(tid, &mut gui) }.is_err() {
                    return None;
                }
                Some((hwnd_to_u64(gui.hwndActive), hwnd_to_u64(gui.hwndFocus)))
            },
            |h| unsafe { IsChild(u64_to_hwnd(id.hwnd), u64_to_hwnd(h)) }.as_bool(),
        )
    }

    fn list_windows(
        &self,
        include_invisible: bool,
        exclude_window_ids: &HashSet<u64>,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        enumerate_windows(include_invisible, exclude_window_ids, &owner_lookup)
    }

    fn resolve_window(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        resolve_window_id(window_id, &owner_lookup)
    }

    fn is_window_alive(&self, window_id: WindowId) -> bool {
        let hwnd = u64_to_hwnd(window_id.hwnd);
        !hwnd.0.is_null() && unsafe { IsWindow(hwnd) }.as_bool()
    }

    fn list_monitors(&self) -> Vec<MonitorInfo> {
        list_monitors()
    }

    fn monitor_for_window(&self, window: &WindowInfo) -> Option<MonitorInfo> {
        monitor_for_window(u64_to_hwnd(window.hwnd))
    }

    fn discover_owned_dialogs(
        &self,
        parent: &WindowInfo,
        policy: DialogInheritancePolicy,
    ) -> Vec<DialogInfo> {
        discover_owned_dialogs(parent, policy)
    }

    fn native_input_backends(&self) -> Vec<Box<dyn InputBackend>> {
        vec![
            Box::new(Win32MessageBackend::new()),
            Box::new(UiAutomationBackend::new()),
        ]
    }

    fn release_held_inputs(&self, releases: &[HeldInputRelease]) {
        for rel in releases {
            let Some(win_id) = rel.target_window else {
                continue;
            };
            let Some(live) = resolve_window_id(win_id, &|_| None) else {
                continue;
            };
            let client_x = rel.position.x.saturating_sub(live.client_rect.left).max(0);
            let client_y = rel.position.y.saturating_sub(live.client_rect.top).max(0);
            Win32MessageBackend::release_checked(
                live.hwnd,
                live.pid,
                client_x,
                client_y,
                &rel.pressed_buttons,
                &rel.held_keys,
            );
        }
    }

    fn get_ui_tree(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        UiAutomationBackend::get_ui_tree(window, max_depth, max_nodes)
    }

    fn window_has_password_edit(&self, window: &WindowInfo) -> bool {
        UiAutomationBackend::window_has_password_edit(window)
    }

    fn is_password_element(&self, window: &WindowInfo, element_id: &str) -> bool {
        UiAutomationBackend::is_password_element(window, element_id)
    }

    fn compute_ui_tree_digest(&self, window: &WindowInfo) -> Option<u64> {
        UiAutomationBackend::compute_tree_digest(window)
    }

    fn capture(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.capture_for_delivery(
            window,
            target,
            options,
            &crunch_mouse_runtime::FrameRequest::full(target),
        )
    }

    fn capture_for_delivery(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &crunch_mouse_runtime::FrameRequest,
    ) -> CaptureResult {
        self.capture_pool
            .capture_for_delivery(window, target, options, request)
    }

    fn capture_raw_rgba(
        &self,
        window: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        self.capture_pool.capture_raw_rgba(window, client_roi)
    }

    fn active_capture_sessions(&self) -> usize {
        self.capture_pool.active_session_count()
    }

    fn invalidate_capture_session(&self, window_id: WindowId) {
        self.capture_pool.invalidate(window_id);
    }

    fn start_overlay(&self) -> Option<Arc<dyn OverlayHost>> {
        Some(Arc::new(OverlayManager::start()))
    }

    fn start_hotkey(
        &self,
        config: HotkeyConfig,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Box<dyn HotkeyHost>> {
        Some(Box::new(EmergencyStopHotkey::start(
            config,
            emergency_flag,
            move |reason| on_trigger(reason),
        )))
    }

    fn sample_human_activity(&self) -> HumanActivitySample {
        sample_human_activity()
    }

    fn supports_human_monitor(&self) -> bool {
        true
    }
}

impl ConfigurableBackend for Win32Backend {
    fn from_runtime_config(config: &RuntimeConfig) -> Self {
        Self::from_config(config)
    }
}

/// Backward-compatible Windows runtime alias backed by `MouseRuntime<Win32Backend>`.
pub type Win32Runtime = MouseRuntime<Win32Backend>;

#[cfg(test)]
mod tests {
    use super::confirmed_background;

    #[test]
    fn background_requires_stable_foreground_and_known_focus() {
        // Window 1 is the target, 2 its child, 3 the human window and 4 its child.
        let check = |before, gui, after| {
            let mut samples = [before, after].into_iter();
            confirmed_background(1, || samples.next().unwrap(), |_| gui, |h| h == 2)
        };
        assert!(check(3, Some((3, 4)), 3));
        assert!(!check(1, Some((1, 4)), 1));
        assert!(!check(3, Some((3, 1)), 3));
        assert!(!check(3, Some((3, 2)), 3));
        assert!(!check(3, Some((3, 4)), 1));
        assert!(!check(3, Some((3, 4)), 5));
        assert!(!check(3, Some((3, 4)), 0));
        assert!(!check(0, Some((3, 4)), 0));
        assert!(!check(3, None, 3));
        assert!(!check(3, Some((0, 4)), 3));
        assert!(!check(3, Some((3, 0)), 3));
        assert!(!check(3, Some((5, 4)), 3));
    }
}
