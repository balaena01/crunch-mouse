use std::collections::HashSet;
use std::sync::RwLock;

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, CoreError, UiTreeSnapshot, WindowId, WindowInfo,
    WindowLiveness,
};

use crate::image_ops::CaptureOptions;
use crate::platform::{PlatformBackend, PlatformCapabilities};
use crate::runtime::{ConfigurableBackend, RuntimeConfig};

/// Minimal OS-independent placeholder backend used on Linux/macOS before Phase 2/3
/// native backends land, and in cross-platform unit tests.
///
/// Cross-platform `CdpBackend`, `AppAdapter`, Lean 4 / `RustMirrorGate` kernel,
/// lock manager, audit logging, and MCP server remain fully functional.
pub struct StubPlatformBackend {
    platform_name: &'static str,
    virtual_windows: RwLock<Vec<WindowInfo>>,
}

impl StubPlatformBackend {
    pub fn for_current_os() -> Self {
        Self::new(std::env::consts::OS)
    }

    pub fn new(platform_name: &'static str) -> Self {
        Self {
            platform_name,
            virtual_windows: RwLock::new(Vec::new()),
        }
    }

    /// Registers an in-memory window entry (useful for CDP-only workflows or unit tests).
    pub fn register_window(&self, window: WindowInfo) {
        let mut guard = self.virtual_windows.write().unwrap();
        guard.retain(|w| w.window_id != window.window_id);
        guard.push(window);
    }

    pub fn remove_window(&self, window_id: WindowId) {
        self.virtual_windows
            .write()
            .unwrap()
            .retain(|w| w.window_id != window_id);
    }

    pub fn clear_windows(&self) {
        self.virtual_windows.write().unwrap().clear();
    }
}

impl Default for StubPlatformBackend {
    fn default() -> Self {
        Self::for_current_os()
    }
}

impl ConfigurableBackend for StubPlatformBackend {
    fn from_runtime_config(_config: &RuntimeConfig) -> Self {
        Self::for_current_os()
    }
}

impl PlatformBackend for StubPlatformBackend {
    fn platform_name(&self) -> &'static str {
        self.platform_name
    }

    fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform_name: self.platform_name.to_string(),
            supports_native_strict_isolated: false,
            supports_virtual_display_isolation: false,
            supports_overlay: false,
            supports_global_hotkey: false,
            supports_human_monitor: false,
            notes: vec![format!(
                "Native OS backend for '{}' is not enabled yet (Phase 1 cross-platform stub); loopback CDP and AppAdapter backends remain available.",
                self.platform_name
            )],
        }
    }

    fn list_windows(
        &self,
        include_invisible: bool,
        exclude_window_ids: &HashSet<u64>,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        self.virtual_windows
            .read()
            .unwrap()
            .iter()
            .filter(|w| !exclude_window_ids.contains(&w.native_id()))
            .filter(|w| include_invisible || w.visible || w.minimized)
            .cloned()
            .map(|mut w| {
                w.owner_agent = owner_lookup(w.window_id);
                w
            })
            .collect()
    }

    fn resolve_window(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        self.virtual_windows
            .read()
            .unwrap()
            .iter()
            .find(|w| w.window_id == window_id)
            .cloned()
            .map(|mut w| {
                w.owner_agent = owner_lookup(w.window_id);
                w
            })
    }

    fn window_liveness(&self, window_id: WindowId) -> WindowLiveness {
        if self
            .virtual_windows
            .read()
            .unwrap()
            .iter()
            .any(|w| w.window_id == window_id)
        {
            WindowLiveness::Alive
        } else {
            WindowLiveness::Closed
        }
    }

    fn get_ui_tree(
        &self,
        _window: &WindowInfo,
        _max_depth: usize,
        _max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        Err(CoreError::NoCompatibleBackend {
            reason: format!(
                "native UI tree extraction is not implemented on '{}' yet; register a loopback CDP endpoint for browser/Electron windows",
                self.platform_name
            ),
        })
    }

    fn capture(
        &self,
        _window: Option<&WindowInfo>,
        _target: &CaptureTarget,
        _options: &CaptureOptions,
    ) -> CaptureResult {
        CaptureResult::failed(CaptureStatus::Unavailable {
            reason: format!(
                "native screen capture is not implemented on '{}' yet; register a loopback CDP endpoint for browser/Electron capture",
                self.platform_name
            ),
        })
    }
}
