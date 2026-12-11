#![cfg(target_os = "macos")]

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crunch_mouse_core::{
    CaptureResult, CaptureTarget, CoreError, DialogInfo, DialogInheritancePolicy,
    HumanActivitySample, InputBackend, MonitorInfo, PointI32, RectI32, UiTreeSnapshot, WindowId,
    WindowInfo,
};
pub use crunch_mouse_runtime::{ConfigurableBackend, MouseRuntime, RuntimeConfig};
use crunch_mouse_runtime::{
    CaptureOptions, HotkeyConfig, HotkeyHost, OverlayHost, PlatformBackend, PlatformCapabilities,
    SideEffectProbe,
};

use crate::ax::MacAxBackend;
use crate::capture::MacosCaptureCache;
use crate::ffi::has_gui_window_server_session;
use crate::hotkey::MacosHotkeyManager;
use crate::model::MacosPermissionsStatus;
use crate::overlay::MacosOverlayManager;
use crate::window::{
    discover_owned_dialogs, enumerate_windows, get_frontmost_window_id, get_physical_cursor_pos,
    is_window_alive, list_monitors, monitor_for_window, query_tcc_permissions, resolve_window_id,
    sample_macos_human_activity,
};

/// macOS side-effect probe for verifying zero physical cursor / focus interference on CDP / AppAdapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosSideEffectProbe;

impl SideEffectProbe for MacosSideEffectProbe {
    fn physical_cursor_pos(&self) -> Option<PointI32> {
        get_physical_cursor_pos()
    }

    fn foreground_window(&self) -> Option<u64> {
        get_frontmost_window_id()
    }
}

/// Native macOS `PlatformBackend` supporting:
/// - `CGWindowListCopyWindowInfo` + `proc_pidinfo(PROC_PIDTBSDINFO)` window discovery & reuse guard
/// - `AXUIElement` non-interfering UI tree, `AXSecureTextField` redaction, and `AXPress`/`AXSetValue`
/// - macOS 12–15+ ScreenCaptureKit-backed window capture via `/usr/sbin/screencapture`
/// - `CGEventSourceSecondsSinceLastEventType` non-blocking human activity sampling
/// - Transparent click-through `NSPanel` overlay & Carbon `RegisterEventHotKey` via helper subprocesses (no `.app` bundle required)
pub struct MacosBackend {
    capture_cache: Arc<MacosCaptureCache>,
}

impl MacosBackend {
    pub fn new() -> Self {
        Self {
            capture_cache: Arc::new(MacosCaptureCache::new()),
        }
    }

    /// Returns live macOS TCC permission status (Accessibility + Screen Recording).
    pub fn tcc_permissions(&self) -> MacosPermissionsStatus {
        query_tcc_permissions()
    }
}

impl Default for MacosBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigurableBackend for MacosBackend {
    fn from_runtime_config(_config: &RuntimeConfig) -> Self {
        Self::new()
    }
}

impl PlatformBackend for MacosBackend {
    fn platform_name(&self) -> &'static str {
        "macos"
    }

    fn platform_capabilities(&self) -> PlatformCapabilities {
        let perms = query_tcc_permissions();
        let gui_session = has_gui_window_server_session();
        let mut notes = vec![
            "Non-interfering STRICT_ISOLATED on macOS uses AXUIElement (MacAx), loopback CDP, and AppAdapter; CGEventPost / CGEventPostToPid is disabled in STRICT_ISOLATED.".into(),
            "macOS shares one physical pointer/focus seat across all displays, so virtual-display input isolation is not supported.".into(),
            "Transparent click-through NSPanel virtual cursor overlay and Carbon RegisterEventHotKey run via dedicated helper subprocesses without requiring an .app bundle or Accessibility permission.".into(),
        ];
        if !gui_session {
            notes.push(
                "No active macOS WindowServer GUI session detected (headless/CI); overlay and global hotkey degrade safely to disabled.".into(),
            );
        }
        notes.extend(perms.missing_permission_notes());

        PlatformCapabilities {
            platform_name: "macos".into(),
            supports_native_strict_isolated: true,
            supports_virtual_display_isolation: false,
            supports_overlay: gui_session,
            supports_global_hotkey: gui_session,
            supports_human_monitor: true,
            notes,
        }
    }

    fn side_effect_probe(&self) -> Arc<dyn SideEffectProbe> {
        Arc::new(MacosSideEffectProbe)
    }

    fn list_windows(
        &self,
        include_invisible: bool,
        exclude_window_ids: &HashSet<u64>,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        enumerate_windows(include_invisible, exclude_window_ids, owner_lookup)
    }

    fn resolve_window(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        resolve_window_id(window_id, owner_lookup)
    }

    fn is_window_alive(&self, window_id: WindowId) -> bool {
        is_window_alive(window_id)
    }

    fn list_monitors(&self) -> Vec<MonitorInfo> {
        list_monitors()
    }

    fn monitor_for_window(&self, window: &WindowInfo) -> Option<MonitorInfo> {
        monitor_for_window(window)
    }

    fn discover_owned_dialogs(
        &self,
        parent: &WindowInfo,
        policy: DialogInheritancePolicy,
    ) -> Vec<DialogInfo> {
        discover_owned_dialogs(parent, policy)
    }

    fn native_input_backends(&self) -> Vec<Box<dyn InputBackend>> {
        vec![Box::new(MacAxBackend::new())]
    }

    fn get_ui_tree(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        MacAxBackend::get_ui_tree(window, max_depth, max_nodes)
    }

    fn window_has_password_edit(&self, window: &WindowInfo) -> bool {
        MacAxBackend::window_has_password_edit(window)
    }

    fn is_password_element(&self, _window: &WindowInfo, element_id: &str) -> bool {
        MacAxBackend::is_password_element(element_id)
    }

    fn compute_ui_tree_digest(&self, window: &WindowInfo) -> Option<u64> {
        MacAxBackend::compute_tree_digest(window)
    }

    fn capture(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.capture_cache.capture_target(window, target, options)
    }

    fn capture_raw_rgba(
        &self,
        window: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        self.capture_cache.capture_raw_rgba(window, client_roi)
    }

    fn active_capture_sessions(&self) -> usize {
        self.capture_cache.active_count()
    }

    fn invalidate_capture_session(&self, window_id: WindowId) {
        self.capture_cache.invalidate(window_id);
    }

    fn start_overlay(&self) -> Option<Arc<dyn OverlayHost>> {
        MacosOverlayManager::start().map(|ov| Arc::new(ov) as Arc<dyn OverlayHost>)
    }

    fn start_hotkey(
        &self,
        config: HotkeyConfig,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Box<dyn HotkeyHost>> {
        MacosHotkeyManager::start(config, emergency_flag, on_trigger)
            .map(|h| Box::new(h) as Box<dyn HotkeyHost>)
    }

    fn sample_human_activity(&self) -> HumanActivitySample {
        sample_macos_human_activity()
    }

    fn supports_human_monitor(&self) -> bool {
        true
    }
}

/// macOS runtime alias backed by `MouseRuntime<MacosBackend>`.
pub type MacosRuntime = MouseRuntime<MacosBackend>;
