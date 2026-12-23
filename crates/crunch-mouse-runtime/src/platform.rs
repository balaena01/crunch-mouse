use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crunch_mouse_core::{
    CaptureResult, CaptureTarget, CoreError, DialogInfo, DialogInheritancePolicy, HeldInputRelease,
    HumanActivitySample, InputBackend, MonitorInfo, PointI32, RectI32, UiTreeSnapshot,
    VirtualCursor, WindowId, WindowInfo, WindowLiveness,
};
use serde::{Deserialize, Serialize};

use crate::image_ops::CaptureOptions;

/// Environment checks are not evidence that a specific application's action succeeded.
/// None means the check is target-specific or unavailable without interacting with the desktop.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EnvironmentReport {
    pub platform: String,
    pub architecture: String,
    pub session: String,
    pub window_discovery: Option<bool>,
    pub native_tree: Option<bool>,
    pub native_capture: Option<bool>,
    pub native_element_actions: Option<bool>,
    pub native_coordinates: Option<bool>,
    pub shared_pointer_injection: bool,
    pub hotkey_registered: Option<bool>,
    pub human_monitor_running: Option<bool>,
    pub guidance: Vec<String>,
}

impl EnvironmentReport {
    pub fn new(platform: &str) -> Self {
        Self {
            platform: platform.to_owned(),
            architecture: std::env::consts::ARCH.into(),
            session: "unknown".into(),
            guidance: vec!["Checks show prerequisites only. Null means untested. / 前提条件のみを確認しました。null は未確認です。".into()],
            ..Default::default()
        }
    }
}

/// High-level OS capability summary reported by a `PlatformBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub platform_name: String,
    pub supports_native_strict_isolated: bool,
    pub supports_virtual_display_isolation: bool,
    pub supports_overlay: bool,
    pub supports_global_hotkey: bool,
    pub supports_human_monitor: bool,
    pub notes: Vec<String>,
}

/// Statistics reported by a platform's transparent virtual cursor overlay host (FR-003).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OverlayStats {
    pub frames_rendered: u64,
    pub avg_frame_ms: f64,
    pub max_frame_ms: f64,
    pub p95_frame_ms: f64,
    pub visible_cursors: usize,
    pub occluded_hidden_cursors: usize,
}

/// Portable emergency-stop global hotkey specification.
///
/// Defaults match Win32 `MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT` (`0x4007`)
/// and `VK_ESCAPE` (`0x1B`) for full backward compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub modifiers: u32,
    pub vk: u32,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            // MOD_ALT (0x1) | MOD_CONTROL (0x2) | MOD_SHIFT (0x4) | MOD_NOREPEAT (0x4000)
            modifiers: 0x4007,
            // VK_ESCAPE (0x1B)
            vk: 0x1B,
        }
    }
}

/// Transparent click-through virtual cursor overlay managed by a platform backend (FR-003).
pub trait OverlayHost: Send + Sync {
    fn sync_cursors(&self, cursors: Vec<VirtualCursor>);
    fn overlay_window_ids(&self) -> HashSet<u64>;
    fn stats(&self) -> OverlayStats;
}

/// Global emergency-stop hotkey registration handle (FR-027).
pub trait HotkeyHost: Send + Sync {
    fn is_registered(&self) -> bool;
}

/// Lightweight probe used by cross-platform IPC backends (CDP / AppAdapter) to verify
/// whether an operation unexpectedly moved the physical cursor or changed OS foreground focus.
pub trait SideEffectProbe: Send + Sync {
    fn physical_cursor_pos(&self) -> Option<PointI32> {
        None
    }

    fn foreground_window(&self) -> Option<u64> {
        None
    }
}

/// No-op side-effect probe for platforms / tests where global pointer or foreground queries
/// are unavailable (e.g. standard Wayland sessions or headless runners).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSideEffectProbe;

impl SideEffectProbe for NoopSideEffectProbe {}

/// Platform abstraction implemented once per OS (`Win32Backend`, future `LinuxBackend`, `MacOsBackend`).
///
/// Keeps all domain state management, Lean 4 formal kernel gating, resource locking,
/// CDP, AppAdapter, audit logging, replay, and image encoding 100% OS-independent
/// inside `MouseRuntime<B>`.
pub trait PlatformBackend: Send + Sync + 'static {
    /// Short canonical OS identifier (`"windows"`, `"linux"`, `"macos"`, `"stub"`).
    fn platform_name(&self) -> &'static str;

    /// Structured capability summary including virtual display isolation support.
    fn platform_capabilities(&self) -> PlatformCapabilities;

    /// A read-only target must not become writable through another backend or plugin.
    fn observation_only(&self, _window_id: WindowId) -> bool {
        false
    }

    fn environment_report(&self) -> EnvironmentReport {
        EnvironmentReport::new(self.platform_name())
    }

    /// Optional one-time platform initialization (e.g. DPI awareness on Windows).
    fn init(&self) {}

    /// Probe used by CDP and AppAdapter to detect physical cursor / foreground side effects.
    fn side_effect_probe(&self) -> Arc<dyn SideEffectProbe> {
        Arc::new(NoopSideEffectProbe)
    }

    /// Enumerates operable top-level windows (FR-013).
    fn list_windows(
        &self,
        include_invisible: bool,
        exclude_window_ids: &HashSet<u64>,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo>;

    /// Resolves a `WindowId` verifying native handle + PID + process start time (FR-013).
    fn resolve_window(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo>;

    /// Resolves a `WindowId` bounded by an absolute `deadline`.
    /// Defaults to `resolve_window` for platforms whose lookup is local and non-blocking.
    fn resolve_window_with_deadline(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
        _deadline: std::time::Instant,
    ) -> Option<WindowInfo> {
        self.resolve_window(window_id, owner_lookup)
    }

    /// Fast liveness check for a previously acquired window (used by human-priority monitor).
    fn is_window_alive(&self, window_id: WindowId) -> bool {
        self.resolve_window(window_id, &|_| None).is_some()
    }

    /// Distinguishes definite window closure (`Closed`) from transient query failures (`Unknown`).
    fn window_liveness(&self, _window_id: WindowId) -> WindowLiveness {
        WindowLiveness::Unknown
    }

    /// Distinguishes definite window closure (`Closed`) from transient query failures (`Unknown`),
    /// bounded by an absolute `deadline`. Timeout or worker-limit failures must return `Unknown`
    /// rather than falsely reporting `Closed`.
    fn window_liveness_with_deadline(
        &self,
        window_id: WindowId,
        _deadline: std::time::Instant,
    ) -> WindowLiveness {
        self.window_liveness(window_id)
    }

    /// Lists attached physical/virtual monitors.
    fn list_monitors(&self) -> Vec<MonitorInfo> {
        Vec::new()
    }

    /// Finds the monitor containing (or nearest to) `window`.
    fn monitor_for_window(&self, _window: &WindowInfo) -> Option<MonitorInfo> {
        None
    }

    /// Discovers owned dialogs/popups spawned by `parent` (FR-015).
    fn discover_owned_dialogs(
        &self,
        _parent: &WindowInfo,
        _policy: DialogInheritancePolicy,
    ) -> Vec<DialogInfo> {
        Vec::new()
    }

    /// Returns OS-native input backends (cross-platform `AppAdapter` and `Cdp` are added automatically).
    fn native_input_backends(&self) -> Vec<Box<dyn InputBackend>> {
        Vec::new()
    }

    /// Releases any held virtual mouse buttons or keys safely on emergency stop / cleanup (FR-027).
    fn release_held_inputs(&self, _releases: &[HeldInputRelease]) {}

    /// Extracts a structured native UI tree (UI Automation / AT-SPI2 / AXUIElement) (FR-011).
    fn get_ui_tree(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError>;

    /// Extracts a structured native UI tree bounded by an absolute `deadline`.
    fn get_ui_tree_with_deadline(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        _deadline: std::time::Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        self.get_ui_tree(window, max_depth, max_nodes)
    }

    /// Detects whether `window` contains a focused/visible password input control (FR-029).
    fn window_has_password_edit(&self, _window: &WindowInfo) -> bool {
        false
    }

    /// Detects whether a specific element ID is a password control (FR-029).
    fn is_password_element(&self, _window: &WindowInfo, _element_id: &str) -> bool {
        false
    }

    /// True when [`Self::secure_field_regions`] runs a real detector on this platform.
    /// Window images are then released only after the detector answered (fail-closed).
    fn supports_secure_field_scan(&self) -> bool {
        false
    }

    /// Lists the secure (password) input fields of `window` in the desktop coordinate space
    /// of `WindowInfo::window_rect`. Must answer within `budget`, must not read field values,
    /// move the pointer or change focus. Runs next to the capture on a separate thread.
    fn secure_field_regions(
        &self,
        _window: &WindowInfo,
        _budget: std::time::Duration,
    ) -> crate::redaction::SecureFieldScan {
        crate::redaction::SecureFieldScan::Unsupported
    }

    /// Fast structural digest of the native UI tree for post-action verification (FR-012).
    fn compute_ui_tree_digest(&self, _window: &WindowInfo) -> Option<u64> {
        None
    }

    /// Captures a window, client area, sub-rect, UI element, monitor, or desktop (FR-009).
    fn capture(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult;

    /// Optional optimized pipeline. Existing external backends retain full-image behavior.
    fn capture_for_delivery(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        _request: &crate::FrameRequest,
    ) -> CaptureResult {
        self.capture(window, target, options)
    }

    /// Optional window-only streaming path. The platform must check the lease before
    /// starting, before returning a frame and before falling back to a one-shot read.
    /// A false lease is a cancellation, not a request to try another capture method.
    fn capture_acquired_window(
        &self,
        window: &WindowInfo,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &crate::FrameRequest,
        _lease: &dyn Fn() -> bool,
    ) -> CaptureResult {
        self.capture_for_delivery(Some(window), target, options, request)
    }

    /// Cancel continuous window capture without waiting for the window's operation turn.
    /// None stops every stream. One-shot backends need no special handling.
    fn stop_capture_streams(&self, _agent: Option<&str>) {}

    /// Captures a raw RGBA8 buffer of a window or client-relative ROI for pixel-diff verification (FR-012).
    fn capture_raw_rgba(
        &self,
        _window: &WindowInfo,
        _client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        None
    }

    /// Number of currently warm pooled capture sessions (e.g. WGC / PipeWire / SCStream).
    fn active_capture_sessions(&self) -> usize {
        0
    }

    /// Invalidates any cached capture session for `window_id`.
    fn invalidate_capture_session(&self, _window_id: WindowId) {}

    /// Starts the transparent click-through virtual cursor overlay if supported.
    fn start_overlay(&self) -> Option<Arc<dyn OverlayHost>> {
        None
    }

    /// Starts the global emergency-stop hotkey listener if supported (FR-027).
    fn start_hotkey(
        &self,
        _config: HotkeyConfig,
        _emergency_flag: Arc<AtomicBool>,
        _on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Box<dyn HotkeyHost>> {
        None
    }

    /// Samples live human activity non-blockingly for human-priority preemption (FR-018).
    fn poll_human_targets(
        &self,
        windows: &[WindowId],
    ) -> (HumanActivitySample, Vec<Option<WindowInfo>>) {
        (
            self.sample_human_activity(),
            windows
                .iter()
                .map(|id| self.resolve_window(*id, &|_| None))
                .collect(),
        )
    }

    fn sample_human_activity(&self) -> HumanActivitySample {
        HumanActivitySample::from_platform(
            0,
            None,
            None,
            None,
            crunch_mouse_core::EngineState::now_ms(),
        )
    }

    /// Whether this backend supports live human-priority polling.
    fn supports_human_monitor(&self) -> bool {
        false
    }
}
