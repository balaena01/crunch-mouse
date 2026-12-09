use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crunch_mouse_core::{
    AgentPermissions, AllowedOp, BackendCapabilities, BackendSelector, CaptureResult,
    CaptureStatus, CaptureTarget, CoordinateContext, CoordinateSpace, CoreError, CursorColor,
    EngineSnapshot, EngineState, ExecutionOutcome, InputAction, InputBackend, OperationMode,
    PointF64, PointI32, UiTreeSnapshot, VerificationStatus, VirtualCursor, WindowId, WindowInfo,
};

use crate::capture::{capture_target, CaptureOptions};
use crate::dpi::{init_dpi_awareness, monitor_for_window};
use crate::hotkey::{EmergencyStopHotkey, HotkeyConfig};
use crate::overlay::{OverlayManager, OverlayStats};
use crate::uia::UiAutomationBackend;
use crate::win32_input::Win32MessageBackend;
use crate::window_discovery::{enumerate_windows, resolve_window_id, u64_to_hwnd};

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub mode: OperationMode,
    pub enable_overlay: bool,
    pub enable_hotkey: bool,
    pub hotkey: HotkeyConfig,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            mode: OperationMode::StrictIsolated,
            enable_overlay: true,
            enable_hotkey: true,
            hotkey: HotkeyConfig::default(),
        }
    }
}

/// Live Windows Computer Use engine runtime combining `EngineState`, Win32/UIA backends,
/// WGC/PrintWindow capture, virtual cursor overlay, and global emergency-stop hotkey.
pub struct Win32Runtime {
    state: Arc<Mutex<EngineState>>,
    emergency_flag: Arc<AtomicBool>,
    backends: Vec<Box<dyn InputBackend>>,
    overlay: Option<OverlayManager>,
    hotkey: Option<EmergencyStopHotkey>,
}

impl Win32Runtime {
    pub fn new(config: RuntimeConfig) -> Self {
        init_dpi_awareness();
        let state = Arc::new(Mutex::new(EngineState::new(config.mode)));
        let emergency_flag = Arc::new(AtomicBool::new(false));
        let backends: Vec<Box<dyn InputBackend>> = vec![
            Box::new(Win32MessageBackend::new()),
            Box::new(UiAutomationBackend::new()),
        ];
        let overlay = if config.enable_overlay {
            Some(OverlayManager::start())
        } else {
            None
        };

        let hotkey = if config.enable_hotkey {
            let state_cb = Arc::clone(&state);
            Some(EmergencyStopHotkey::start(
                config.hotkey,
                Arc::clone(&emergency_flag),
                move |reason| {
                    if let Ok(mut st) = state_cb.lock() {
                        let releases = st.trigger_emergency_stop(reason);
                        for rel in releases {
                            if let Some(win) = rel.target_window {
                                Win32MessageBackend::release_held_inputs(
                                    win.hwnd,
                                    rel.position.x,
                                    rel.position.y,
                                    &rel.pressed_buttons,
                                    &rel.held_keys,
                                );
                            }
                        }
                    }
                },
            ))
        } else {
            None
        };

        Self {
            state,
            emergency_flag,
            backends,
            overlay,
            hotkey,
        }
    }

    pub fn is_hotkey_registered(&self) -> bool {
        self.hotkey
            .as_ref()
            .is_some_and(EmergencyStopHotkey::is_registered)
    }

    pub fn overlay_stats(&self) -> Option<OverlayStats> {
        self.overlay.as_ref().map(OverlayManager::stats)
    }

    pub fn overlay_hwnds(&self) -> HashSet<u64> {
        self.exclude_hwnds()
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.emergency_flag.load(Ordering::SeqCst)
    }

    pub fn sync_overlay_now(&self) {
        self.sync_overlay();
    }

    pub fn set_cursor_activity(&self, cursor_id: &str, label: &str) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(cur) = st.get_cursor_mut(cursor_id) {
                cur.activity_label = label.to_string();
            }
        }
        self.sync_overlay();
    }

    fn sync_overlay(&self) {
        if let Some(ref ov) = self.overlay {
            if let Ok(st) = self.state.lock() {
                ov.sync_cursors(st.cursors());
            }
        }
    }

    fn exclude_hwnds(&self) -> HashSet<u64> {
        self.overlay
            .as_ref()
            .map(OverlayManager::overlay_hwnds)
            .unwrap_or_default()
    }

    /// Lists operable top-level windows (FR-013).
    pub fn list_windows(&self, include_invisible: bool) -> Vec<WindowInfo> {
        let owners = self.state.lock().ok();
        let exclude = self.exclude_hwnds();
        enumerate_windows(include_invisible, &exclude, &|wid| {
            owners
                .as_ref()
                .and_then(|st| st.owner_of(wid).map(str::to_string))
        })
    }

    /// Resolves a `WindowId` verifying HWND + PID + process creation time (FR-013).
    pub fn resolve_window(&self, window_id: WindowId) -> Result<WindowInfo, CoreError> {
        let owners = self.state.lock().ok();
        resolve_window_id(window_id, &|wid| {
            owners
                .as_ref()
                .and_then(|st| st.owner_of(wid).map(str::to_string))
        })
        .ok_or(CoreError::WindowNotFound { window_id })
    }

    /// Queries capabilities across all registered backends for a window (FR-005).
    pub fn get_capabilities(
        &self,
        window_id: Option<WindowId>,
    ) -> Result<Vec<BackendCapabilities>, CoreError> {
        let dummy_or_real = if let Some(wid) = window_id {
            self.resolve_window(wid)?
        } else {
            WindowInfo {
                window_id: WindowId::new(0, 0, 0),
                canonical_id: WindowId::new(0, 0, 0).canonical(),
                hwnd: 0,
                pid: 0,
                process_start_time_100ns: 0,
                app_name: "generic".into(),
                title: String::new(),
                class_name: String::new(),
                window_rect: Default::default(),
                client_rect: Default::default(),
                dpi: 96,
                visible: true,
                minimized: false,
                owner_agent: None,
                available_backends: vec![],
                is_elevated: None,
            }
        };
        Ok(self
            .backends
            .iter()
            .map(|b| b.capabilities(&dummy_or_real))
            .collect())
    }

    pub fn create_cursor(
        &self,
        agent_id: &str,
        color: Option<CursorColor>,
        permissions: Option<AgentPermissions>,
        task_id: Option<String>,
    ) -> Result<VirtualCursor, CoreError> {
        self.check_emergency_atomic()?;
        let cursor = self
            .state
            .lock()
            .unwrap()
            .create_cursor(agent_id, color, permissions, task_id)?;
        self.sync_overlay();
        Ok(cursor)
    }

    pub fn destroy_cursor(&self, cursor_id: &str) -> Result<(), CoreError> {
        let release = self.state.lock().unwrap().destroy_cursor(cursor_id)?;
        if let Some(win) = release.target_window {
            Win32MessageBackend::release_held_inputs(
                win.hwnd,
                release.position.x,
                release.position.y,
                &release.pressed_buttons,
                &release.held_keys,
            );
        }
        self.sync_overlay();
        Ok(())
    }

    pub fn set_cursor_visible(
        &self,
        cursor_id: &str,
        visible: bool,
    ) -> Result<VirtualCursor, CoreError> {
        let cur = self
            .state
            .lock()
            .unwrap()
            .set_cursor_visible(cursor_id, visible)?;
        self.sync_overlay();
        Ok(cur)
    }

    pub fn acquire_window(
        &self,
        agent_id: &str,
        window_id: WindowId,
        cursor_id: Option<&str>,
    ) -> Result<WindowInfo, CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.state
            .lock()
            .unwrap()
            .acquire_window(agent_id, &live, cursor_id)?;
        self.sync_overlay();
        self.resolve_window(window_id)
    }

    pub fn release_window(&self, agent_id: &str, window_id: WindowId) -> Result<(), CoreError> {
        self.state
            .lock()
            .unwrap()
            .release_window(agent_id, window_id)?;
        self.sync_overlay();
        Ok(())
    }

    /// Captures a screenshot and registers `SnapshotMeta` for stale-click validation (FR-009 / FR-010).
    pub fn screenshot(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: Option<WindowId>,
        target: CaptureTarget,
        options: CaptureOptions,
    ) -> Result<CaptureResult, CoreError> {
        self.check_emergency_atomic()?;
        let is_desktop = matches!(
            target,
            CaptureTarget::Desktop | CaptureTarget::Monitor { .. }
        );
        let live = match window_id {
            Some(wid) => Some(self.resolve_window(wid)?),
            None => None,
        };
        self.state.lock().unwrap().authorize_observation(
            agent_id,
            cursor_id,
            live.as_ref(),
            AllowedOp::Screenshot,
            is_desktop,
        )?;

        let mut res = capture_target(live.as_ref(), &target, &options);
        if matches!(res.status, CaptureStatus::Captured { .. }) {
            if let Some(meta) = res.meta.take() {
                let registered = self.state.lock().unwrap().register_snapshot(meta);
                res.meta = Some(registered);
            }
        }
        Ok(res)
    }

    /// Extracts a structured UI Automation tree (FR-011). Marked untrusted external data (FR-026).
    pub fn get_ui_tree(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: WindowId,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.state.lock().unwrap().authorize_observation(
            agent_id,
            cursor_id,
            Some(&live),
            AllowedOp::ReadUiTree,
            false,
        )?;
        UiAutomationBackend::get_ui_tree(&live, max_depth, max_nodes)
    }

    /// Resolves a coordinate in any `CoordinateSpace` into `(client_pt, desktop_pt)`.
    pub fn resolve_point(
        &self,
        live: &WindowInfo,
        pt: PointF64,
        space: CoordinateSpace,
        snapshot_id: Option<&str>,
    ) -> Result<(PointI32, PointI32), CoreError> {
        let mon_rect = monitor_for_window(u64_to_hwnd(live.hwnd)).map(|m| m.rect);
        let ctx = if let Some(sid) = snapshot_id {
            let st = self.state.lock().unwrap();
            let meta = st.validate_snapshot(sid, live, None)?;
            CoordinateContext::from_snapshot(meta, mon_rect)
        } else {
            CoordinateContext::from_window(live, mon_rect)
        };
        let client = ctx.transform(pt, space, CoordinateSpace::Client)?.round_i32();
        let desktop = ctx
            .transform(pt, space, CoordinateSpace::DesktopAbsolute)?
            .round_i32();
        Ok((client, desktop))
    }

    /// Authorizes, executes, updates virtual cursor/overlay, and audits an input action.
    pub fn execute_action(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        action: InputAction,
        snapshot_id: Option<&str>,
        verify_ui_change: bool,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_action_with_label(
            agent_id,
            cursor_id,
            window_id,
            action,
            snapshot_id,
            verify_ui_change,
            None,
        )
    }

    /// Same as `execute_action`, with an optional human-readable overlay activity label.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_action_with_label(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        action: InputAction,
        snapshot_id: Option<&str>,
        verify_ui_change: bool,
        activity_label: Option<&str>,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;

        // Central authorization + stale snapshot validation.
        let (mode, task_id) = {
            let mut st = self.state.lock().unwrap();
            if let Err(err) = st.authorize_action(agent_id, cursor_id, &live, &action, snapshot_id)
            {
                st.record_audit(
                    agent_id,
                    None,
                    Some(window_id),
                    &action,
                    None,
                    VerificationStatus::Denied {
                        reason: err.to_string(),
                    },
                    Some(err.to_string()),
                );
                return Err(err);
            }
            let tid = st.get_cursor(cursor_id).and_then(|c| c.task_id.clone());
            (st.mode(), tid)
        };

        let before_digest = if verify_ui_change {
            UiAutomationBackend::compute_tree_digest(&live)
        } else {
            None
        };

        // Re-check emergency stop latch immediately before dispatching OS events.
        self.check_emergency_atomic()?;

        let mut outcome =
            BackendSelector::execute_with_fallback(&self.backends, mode, &live, &action)?;

        if verify_ui_change {
            if let Some(before) = before_digest {
                if let Some(after) = UiAutomationBackend::compute_tree_digest(&live) {
                    if before != after {
                        outcome.verification = VerificationStatus::Verified {
                            evidence: "uia_tree_digest_changed".into(),
                        };
                    }
                }
            }
        }

        let desktop_pos = match &action {
            InputAction::Move { x, y }
            | InputAction::Click { x, y, .. }
            | InputAction::DoubleClick { x, y, .. }
            | InputAction::MouseDown { x, y, .. }
            | InputAction::MouseUp { x, y, .. }
            | InputAction::Scroll { x, y, .. } => Some(PointI32::new(
                live.client_rect.left + *x,
                live.client_rect.top + *y,
            )),
            InputAction::Drag { to_x, to_y, .. } => Some(PointI32::new(
                live.client_rect.left + *to_x,
                live.client_rect.top + *to_y,
            )),
            _ => None,
        };

        {
            let mut st = self.state.lock().unwrap();
            let label = activity_label.unwrap_or_else(|| action.name());
            st.apply_cursor_update(cursor_id, desktop_pos, &action, label);
            st.record_audit(
                agent_id,
                task_id,
                Some(window_id),
                &action,
                Some(outcome.backend),
                outcome.verification.clone(),
                None,
            );
        }
        self.sync_overlay();
        Ok(outcome)
    }

    pub fn get_state(&self) -> EngineSnapshot {
        self.state.lock().unwrap().snapshot()
    }

    pub fn pause(&self, agent_id: &str) {
        self.state.lock().unwrap().pause_agent(agent_id);
        self.sync_overlay();
    }

    pub fn resume(&self, agent_id: &str) -> Result<(), CoreError> {
        self.check_emergency_atomic()?;
        self.state.lock().unwrap().resume_agent(agent_id)?;
        self.sync_overlay();
        Ok(())
    }

    /// Triggers global emergency stop immediately (FR-027).
    pub fn emergency_stop(&self, reason: &str) -> usize {
        self.emergency_flag.store(true, Ordering::SeqCst);
        let releases = self.state.lock().unwrap().trigger_emergency_stop(reason);
        let count = releases.len();
        for rel in releases {
            if let Some(win) = rel.target_window {
                Win32MessageBackend::release_held_inputs(
                    win.hwnd,
                    rel.position.x,
                    rel.position.y,
                    &rel.pressed_buttons,
                    &rel.held_keys,
                );
            }
        }
        self.sync_overlay();
        count
    }

    pub fn reset_emergency_stop(&self) {
        self.emergency_flag.store(false, Ordering::SeqCst);
        self.state.lock().unwrap().reset_emergency_stop();
        self.sync_overlay();
    }

    fn check_emergency_atomic(&self) -> Result<(), CoreError> {
        if self.emergency_flag.load(Ordering::SeqCst) {
            let reason = self
                .state
                .lock()
                .ok()
                .and_then(|st| st.emergency_stop_reason().map(str::to_string))
                .unwrap_or_else(|| "emergency stop active".into());
            return Err(CoreError::EmergencyStopActive { reason });
        }
        Ok(())
    }
}
