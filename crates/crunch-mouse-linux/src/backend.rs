use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use x11rb::connection::Connection;
use x11rb::rust_connection::RustConnection;

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, CoreError, DialogInfo, DialogInheritancePolicy,
    HeldInputRelease, HumanActivitySample, InputBackend, MonitorInfo, PointI32, RectI32,
    UiTreeSnapshot, WindowId, WindowInfo, WindowLiveness,
};
pub use crunch_mouse_runtime::{ConfigurableBackend, MouseRuntime, RuntimeConfig};
use crunch_mouse_runtime::{
    CaptureOptions, HotkeyConfig, HotkeyHost, OverlayHost, PlatformBackend, PlatformCapabilities,
    SideEffectProbe,
};

use crate::atspi::AtSpi2Backend;
use crate::hotkey::LinuxHotkeyManager;
use crate::virtual_display::{
    VirtualDisplayConfig, VirtualDisplayInputBackend, VirtualDisplayRegistry, VirtualDisplaySession,
};
use crate::x11_capture::X11CaptureCache;
use crate::x11_human::sample_x11_human_activity;
use crate::x11_overlay::X11OverlayManager;
use crate::x11_window::X11Client;

/// Linux side-effect probe for CDP / AppAdapter verification on shared X11 desktops.
pub struct LinuxSideEffectProbe {
    active_display: Arc<RwLock<Option<String>>>,
    registry: Arc<VirtualDisplayRegistry>,
}

impl SideEffectProbe for LinuxSideEffectProbe {
    fn physical_cursor_pos(&self) -> Option<PointI32> {
        let disp = self.active_display.read().unwrap().clone()?;
        if self.registry.is_isolated(&disp) {
            return None;
        }
        let client = X11Client::connect(Some(&disp)).ok()?;
        client.query_pointer().map(|(pt, _)| pt)
    }

    fn foreground_window(&self) -> Option<u64> {
        let disp = self.active_display.read().unwrap().clone()?;
        if self.registry.is_isolated(&disp) {
            return None;
        }
        let client = X11Client::connect(Some(&disp)).ok()?;
        client.get_active_window().map(u64::from)
    }
}

/// Native Linux `PlatformBackend` supporting:
/// - X11 / EWMH window discovery & `/proc/<pid>/stat` PID-reuse protection
/// - XComposite / GetImage window & desktop capture
/// - AT-SPI2 D-Bus non-interfering UI tree, password detection, and element actions
/// - Managed `Xvfb` / `Xephyr` virtual-display isolation with guarded XTest input
/// - XShape click-through virtual cursor overlay and non-blocking human-priority polling
/// - Graceful degradation on pure Wayland or headless systems (CDP & AppAdapter stay active)
pub struct LinuxBackend {
    active_display: Arc<RwLock<Option<String>>>,
    registry: Arc<VirtualDisplayRegistry>,
    capture_cache: Arc<X11CaptureCache>,
}

impl LinuxBackend {
    pub fn new() -> Self {
        let registry = Arc::new(VirtualDisplayRegistry::new());
        let initial_display = match std::env::var("CRUNCH_MOUSE_ISOLATED_DISPLAY") {
            Ok(display) if !display.trim().is_empty() => {
                let name = display.trim();
                if registry.is_isolated(name)
                    && X11Client::connect(Some(name)).is_ok_and(|client| registry.verify(&client))
                {
                    Some(name.to_string())
                } else {
                    None
                }
            }
            _ => std::env::var("DISPLAY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        };
        Self {
            active_display: Arc::new(RwLock::new(initial_display)),
            registry,
            capture_cache: Arc::new(X11CaptureCache::new()),
        }
    }

    /// Creates a `LinuxBackend` targeting an explicit X11 display (or `None` for headless/no-X11).
    pub fn with_display(display: Option<String>) -> Self {
        Self {
            active_display: Arc::new(RwLock::new(display)),
            registry: Arc::new(VirtualDisplayRegistry::default()),
            capture_cache: Arc::new(X11CaptureCache::new()),
        }
    }

    /// Starts a managed isolated `Xvfb` or `Xephyr` display and switches this backend to it.
    pub fn start_virtual_display(
        &self,
        config: VirtualDisplayConfig,
    ) -> Result<Arc<VirtualDisplaySession>, String> {
        let session = self.registry.start_display(config)?;
        *self.active_display.write().unwrap() = Some(session.display_name().to_string());
        Ok(session)
    }

    /// Registers an existing external isolated display and points this backend at it.
    pub fn attach_isolated_display(&self, display: &str) {
        let _ = self.try_attach_isolated_display(display);
    }

    pub fn try_attach_isolated_display(&self, display: &str) -> Result<(), CoreError> {
        let display = display.trim();
        self.registry.register_external_isolated(display);
        let verified = self.registry.is_isolated(display)
            && X11Client::connect(Some(display)).is_ok_and(|client| self.registry.verify(&client));
        *self.active_display.write().unwrap() = verified.then(|| display.to_string());
        if verified {
            Ok(())
        } else {
            Err(CoreError::TargetMismatch)
        }
    }

    pub fn active_display(&self) -> Option<String> {
        self.active_display.read().unwrap().clone()
    }

    pub fn is_active_display_isolated(&self) -> bool {
        self.active_display
            .read()
            .unwrap()
            .as_deref()
            .is_some_and(|d| self.registry.is_verified(d))
    }

    pub fn registry(&self) -> &Arc<VirtualDisplayRegistry> {
        &self.registry
    }

    // Emergency shortcuts belong to the human's host, even during isolated input.
    // None selects the portal path in LinuxHotkeyManager::start.
    fn hotkey_display(&self) -> Option<String> {
        let active = self.active_display()?;
        if !self.registry.is_isolated(&active) {
            return Some(active);
        }
        let host = std::env::var("DISPLAY").ok()?;
        // The registry accepts both :N and :N.0 for a local isolated server.
        let server = host.trim().strip_suffix(".0").unwrap_or(host.trim());
        if server.is_empty()
            || self.registry.is_isolated(server)
            || self.registry.is_isolated(&format!("{server}.0"))
        {
            return None;
        }
        Some(host)
    }

    fn connect_x11_for_display(
        disp: &str,
        registry: &VirtualDisplayRegistry,
    ) -> Option<X11Client> {
        let client = X11Client::connect(Some(disp)).ok()?;
        if registry.is_isolated(disp) && !registry.verify(&client) {
            return None;
        }
        Some(client)
    }

    fn connect_x11(&self) -> Option<X11Client> {
        let disp = self.active_display.read().unwrap().clone()?;
        Self::connect_x11_for_display(&disp, &self.registry)
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigurableBackend for LinuxBackend {
    fn from_runtime_config(_config: &RuntimeConfig) -> Self {
        Self::new()
    }
}

impl PlatformBackend for LinuxBackend {
    fn platform_name(&self) -> &'static str {
        "linux"
    }

    fn observation_only(&self, window_id: WindowId) -> bool {
        crate::wayland::is_accessible_window(window_id)
    }

    fn environment_report(&self) -> crunch_mouse_runtime::EnvironmentReport {
        let mut report = crunch_mouse_runtime::EnvironmentReport::new("linux");
        let x11 = self.connect_x11().is_some();
        let wayland = crate::wayland::wayland_session();
        let isolated = x11 && self.is_active_display_isolated();
        let accessible = AtSpi2Backend::is_available();
        report.session = match (isolated, x11, wayland) {
            (true, _, _) => "isolated_x11",
            (_, true, true) => "wayland_x11",
            (_, false, true) => "wayland",
            (_, true, false) => "x11",
            _ => "headless",
        }
        .into();
        report.window_discovery = Some(x11 || (wayland && accessible));
        report.native_tree = Some((wayland || x11) && accessible);
        report.native_capture = Some(x11);
        report.native_element_actions = Some(x11 && accessible);
        report.native_coordinates = Some(isolated);
        if !isolated && std::env::var_os("CRUNCH_MOUSE_ISOLATED_DISPLAY").is_some() {
            report.guidance.push("Isolated server unverified. XTest disabled. / 隔離サーバーを確認できないためXTestを無効にしました。".into());
        }
        if wayland && !isolated {
            report.guidance.push(
                "Native Wayland windows are read-only. / Wayland固有のウィンドウは参照専用です。"
                    .into(),
            );
        }
        if !isolated {
            report.guidance.push("Use an isolated virtual display for XTest. / XTestには隔離ディスプレイが必要です。".into());
        }
        report
    }

    fn platform_capabilities(&self) -> PlatformCapabilities {
        let x11_connected = self.connect_x11().is_some();
        let isolated = self.is_active_display_isolated();
        let atspi_ok = AtSpi2Backend::is_available();
        let wayland = crate::wayland::wayland_session();
        // Probe the same route as start_hotkey without grabbing the key. The
        // runtime reports actual grab success in EnvironmentReport.hotkey_registered.
        let hotkey_display = self.hotkey_display();
        let wayland_portal_hotkey = (wayland || hotkey_display.is_none())
            && LinuxHotkeyManager::is_wayland_global_shortcuts_available();
        let x11_hotkey = !wayland
            && hotkey_display.as_deref().is_some_and(|display| {
                if self.active_display().as_deref() == Some(display) {
                    return x11_connected;
                }
                RustConnection::connect(Some(display))
                    .is_ok_and(|(conn, screen)| screen < conn.setup().roots.len())
            });
        let mut notes = vec![
            "Non-interfering STRICT_ISOLATED on shared desktops uses AT-SPI2, loopback CDP, and AppAdapter (XTest is strictly forbidden on shared desktops).".into(),
            "Coordinate-based XTest automation is permitted only inside managed or explicitly registered Xvfb/Xephyr isolated virtual displays.".into(),
        ];
        if !x11_connected {
            notes.push(
                "No X11 DISPLAY reachable in this session (pure Wayland or headless); degraded safely with CDP, AppAdapter, and on-demand Xvfb/Xephyr virtual display support.".into(),
            );
        }
        if wayland_portal_hotkey {
            notes.push(
                "Global emergency-stop hotkey uses org.freedesktop.portal.GlobalShortcuts on Wayland.".into(),
            );
        }
        if !atspi_ok {
            notes.push(
                "AT-SPI2 D-Bus accessibility bus not detected in this session.".into(),
            );
        }
        if wayland && !isolated {
            notes.push("Native Wayland targets expose AT-SPI trees only. Use an isolated display for input. / Wayland 固有の対象は要素参照のみ。入力には隔離ディスプレイを使います。".into());
        }
        PlatformCapabilities {
            platform_name: "linux".into(),
            // Static implementation support. EnvironmentReport describes live prerequisites.
            supports_native_strict_isolated: true,
            supports_virtual_display_isolation: true,
            supports_overlay: x11_connected && !isolated,
            supports_global_hotkey: x11_hotkey || wayland_portal_hotkey,
            supports_human_monitor: x11_connected && !isolated,
            notes,
        }
    }

    fn side_effect_probe(&self) -> Arc<dyn SideEffectProbe> {
        Arc::new(LinuxSideEffectProbe {
            active_display: Arc::clone(&self.active_display),
            registry: Arc::clone(&self.registry),
        })
    }

    fn list_windows(
        &self,
        include_invisible: bool,
        exclude_window_ids: &HashSet<u64>,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        let isolated = self.is_active_display_isolated();
        let mut windows = self
            .connect_x11()
            .map(|x11| {
                x11.enumerate_windows(
                    include_invisible,
                    exclude_window_ids,
                    isolated,
                    owner_lookup,
                )
            })
            .unwrap_or_default();
        if !isolated && crate::wayland::wayland_session() {
            let x11_targets: HashSet<_> =
                windows.iter().map(|w| (w.pid, w.title.clone())).collect();
            windows.extend(
                crate::wayland::list_accessible_windows(None, exclude_window_ids, owner_lookup)
                    .into_iter()
                    .filter(|w| !x11_targets.contains(&(w.pid, w.title.clone()))),
            );
        }
        windows
    }

    fn resolve_window(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        let isolated = self.is_active_display_isolated();
        if self.observation_only(window_id) {
            if isolated {
                return None;
            }
            let mut matches = crate::wayland::list_accessible_windows(
                Some(window_id),
                &HashSet::new(),
                owner_lookup,
            );
            return if matches.len() == 1 {
                matches.pop()
            } else {
                None
            };
        }
        let x11 = self.connect_x11()?;
        x11.resolve_window_id(window_id, isolated, owner_lookup)
    }

    fn resolve_window_with_deadline(
        &self,
        window_id: WindowId,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
        deadline: std::time::Instant,
    ) -> Option<WindowInfo> {
        let isolated = self.is_active_display_isolated();
        if self.observation_only(window_id) {
            if isolated {
                return None;
            }
            let mut matches = crate::wayland::list_accessible_windows_with_deadline(
                Some(window_id),
                &HashSet::new(),
                owner_lookup,
                deadline,
            );
            return if matches.len() == 1 {
                matches.pop()
            } else {
                None
            };
        }
        let disp = self.active_display.read().unwrap().clone()?;
        let registry = Arc::clone(&self.registry);
        crate::x11_window::run_x11_with_deadline(deadline, move || {
            let x11 = Self::connect_x11_for_display(&disp, &registry)?;
            x11.resolve_window_id(window_id, isolated, &|_| None)
        })
        .flatten()
        .map(|mut info| {
            info.owner_agent = owner_lookup(info.window_id);
            info
        })
    }

    fn is_window_alive(&self, window_id: WindowId) -> bool {
        if self.observation_only(window_id) {
            return self.resolve_window(window_id, &|_| None).is_some();
        }
        let Some(x11) = self.connect_x11() else {
            return false;
        };
        u32::try_from(window_id.native_id())
            .ok()
            .is_some_and(|w| x11.is_window_alive(w))
    }

    fn window_liveness(&self, window_id: WindowId) -> WindowLiveness {
        if self.observation_only(window_id) {
            return WindowLiveness::Unknown;
        }
        let Some(x11) = self.connect_x11() else {
            return WindowLiveness::Unknown;
        };
        let Ok(w) = u32::try_from(window_id.native_id()) else {
            return WindowLiveness::Closed;
        };
        x11.window_liveness(w)
    }

    fn window_liveness_with_deadline(
        &self,
        window_id: WindowId,
        deadline: std::time::Instant,
    ) -> WindowLiveness {
        if self.observation_only(window_id) {
            return WindowLiveness::Unknown;
        }
        let Some(disp) = self.active_display.read().unwrap().clone() else {
            return WindowLiveness::Unknown;
        };
        let Ok(w) = u32::try_from(window_id.native_id()) else {
            return WindowLiveness::Closed;
        };
        let registry = Arc::clone(&self.registry);
        crate::x11_window::run_x11_with_deadline(deadline, move || {
            let Some(x11) = Self::connect_x11_for_display(&disp, &registry) else {
                return WindowLiveness::Unknown;
            };
            x11.window_liveness(w)
        })
        .unwrap_or(WindowLiveness::Unknown)
    }

    fn list_monitors(&self) -> Vec<MonitorInfo> {
        self.connect_x11()
            .map(|x11| x11.list_monitors())
            .unwrap_or_default()
    }

    fn monitor_for_window(&self, window: &WindowInfo) -> Option<MonitorInfo> {
        if self.observation_only(window.window_id) {
            return None;
        }
        self.connect_x11()?.monitor_for_window(window)
    }

    fn discover_owned_dialogs(
        &self,
        parent: &WindowInfo,
        policy: DialogInheritancePolicy,
    ) -> Vec<DialogInfo> {
        if self.observation_only(parent.window_id) {
            return Vec::new();
        }
        let Some(x11) = self.connect_x11() else {
            return Vec::new();
        };
        let isolated = self.is_active_display_isolated();
        x11.discover_owned_dialogs(parent, policy, isolated)
    }

    fn native_input_backends(&self) -> Vec<Box<dyn InputBackend>> {
        vec![
            Box::new(VirtualDisplayInputBackend::new(
                Arc::clone(&self.active_display),
                Arc::clone(&self.registry),
            )),
            Box::new(AtSpi2Backend::new()),
        ]
    }

    fn release_held_inputs(&self, releases: &[HeldInputRelease]) {
        let vdi = VirtualDisplayInputBackend::new(
            Arc::clone(&self.active_display),
            Arc::clone(&self.registry),
        );
        for rel in releases {
            vdi.release_for_window(rel.target_window, &rel.pressed_buttons, &rel.held_keys);
        }
    }

    fn get_ui_tree(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        AtSpi2Backend::get_ui_tree(window, max_depth, max_nodes)
    }

    fn get_ui_tree_with_deadline(
        &self,
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        deadline: std::time::Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        AtSpi2Backend::get_ui_tree_with_deadline(window, max_depth, max_nodes, deadline)
    }

    fn window_has_password_edit(&self, window: &WindowInfo) -> bool {
        AtSpi2Backend::window_has_password_edit(window)
    }

    fn is_password_element(&self, window: &WindowInfo, element_id: &str) -> bool {
        AtSpi2Backend::is_password_in_window(window, element_id)
    }

    fn supports_secure_field_scan(&self) -> bool {
        !self.is_active_display_isolated() && AtSpi2Backend::is_available()
    }

    fn secure_field_regions(
        &self,
        window: &WindowInfo,
        budget: std::time::Duration,
    ) -> crunch_mouse_runtime::SecureFieldScan {
        if self.is_active_display_isolated() {
            return crunch_mouse_runtime::SecureFieldScan::Unsupported;
        }
        AtSpi2Backend::secure_field_regions(window, budget)
    }

    fn compute_ui_tree_digest(&self, window: &WindowInfo) -> Option<u64> {
        AtSpi2Backend::compute_tree_digest(window)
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
        let Some(x11) = self.connect_x11() else {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "X11 DISPLAY is unavailable (pure Wayland or headless); register a loopback CDP endpoint or start an isolated Xvfb/Xephyr virtual display".into(),
            });
        };
        self.capture_cache
            .capture_for_delivery(&x11, window, target, options, request)
    }

    fn capture_raw_rgba(
        &self,
        window: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let x11 = self.connect_x11()?;
        self.capture_cache.capture_raw_rgba(&x11, window, client_roi)
    }

    fn active_capture_sessions(&self) -> usize {
        self.capture_cache.active_count()
    }

    fn invalidate_capture_session(&self, window_id: WindowId) {
        self.capture_cache.invalidate(window_id);
    }

    fn start_overlay(&self) -> Option<Arc<dyn OverlayHost>> {
        if self.is_active_display_isolated() {
            // Headless Xvfb displays do not need an interactive visual cursor overlay.
            return None;
        }
        let disp = self.active_display.read().unwrap().clone()?;
        X11OverlayManager::start(disp).map(|ov| Arc::new(ov) as Arc<dyn OverlayHost>)
    }

    fn start_hotkey(
        &self,
        config: HotkeyConfig,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Box<dyn HotkeyHost>> {
        let disp = self.hotkey_display();
        LinuxHotkeyManager::start(disp.as_deref(), config, emergency_flag, on_trigger)
            .map(|h| Box::new(h) as Box<dyn HotkeyHost>)
    }

    fn poll_human_targets(
        &self,
        windows: &[WindowId],
    ) -> (HumanActivitySample, Vec<Option<WindowInfo>>) {
        let isolated = self.is_active_display_isolated();
        let x11 = self.connect_x11();
        let sample = sample_x11_human_activity(x11.as_ref(), isolated);
        let resolved = windows
            .iter()
            .map(|id| {
                if self.observation_only(*id) {
                    return self.resolve_window(*id, &|_| None);
                }
                x11.as_ref()?.resolve_window_id(*id, isolated, &|_| None)
            })
            .collect();
        (sample, resolved)
    }

    fn sample_human_activity(&self) -> HumanActivitySample {
        let isolated = self.is_active_display_isolated();
        let x11 = self.connect_x11();
        sample_x11_human_activity(x11.as_ref(), isolated)
    }

    fn supports_human_monitor(&self) -> bool {
        !self.is_active_display_isolated() && self.connect_x11().is_some()
    }
}

/// Linux runtime alias backed by `MouseRuntime<LinuxBackend>`.
pub type LinuxRuntime = MouseRuntime<LinuxBackend>;
