use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AcquiredWindowTarget, AgentPermissions, AllowedOp, AuditEntry, BackendCapabilities,
    BackendSelector, CaptureResult, CaptureStatus, CaptureTarget, CoordinateContext,
    CoordinateSpace, CoreError, CursorColor, DialogInfo, DialogInheritancePolicy, EngineEvent,
    EngineSnapshot, EngineState, EventRecord, ExecutionOutcome, HeldInputRelease,
    HumanActivitySample, InputAction, InputBackend, LockGrant, LockMode, LockWaitPolicy,
    OperationMode, PointF64, PointI32, PreemptionTransition, RectI32, ResourceKind, ResumePolicy,
    UiTreeSnapshot, VerificationStatus, VirtualCursor, WindowId, WindowInfo,
};

use crate::capture::CaptureOptions;
use crate::capture_pool::WgcSessionPool;
use crate::dialog::discover_owned_dialogs;
use crate::dpi::{init_dpi_awareness, monitor_for_window};
use crate::hotkey::{EmergencyStopHotkey, HotkeyConfig};
use crate::human_monitor::HumanPriorityMonitor;
use crate::overlay::{OverlayManager, OverlayStats};
use crate::uia::UiAutomationBackend;
use crate::win32_input::Win32MessageBackend;
use crate::window_discovery::{enumerate_windows, resolve_window_id, u64_to_hwnd};

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub mode: OperationMode,
    pub enable_overlay: bool,
    pub enable_hotkey: bool,
    pub enable_human_monitor: bool,
    pub hotkey: HotkeyConfig,
    pub default_resume_policy: ResumePolicy,
    pub dialog_inheritance: DialogInheritancePolicy,
    pub audit_log_path: Option<PathBuf>,
    pub wgc_pool_max_sessions: usize,
    pub wgc_pool_idle_ttl_secs: u64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            mode: OperationMode::StrictIsolated,
            enable_overlay: true,
            enable_hotkey: true,
            enable_human_monitor: true,
            hotkey: HotkeyConfig::default(),
            default_resume_policy: ResumePolicy::default(),
            dialog_inheritance: DialogInheritancePolicy::default(),
            audit_log_path: None,
            wgc_pool_max_sessions: 8,
            wgc_pool_idle_ttl_secs: 30,
        }
    }
}

/// Live Windows Computer Use engine runtime (Phase 1 + Phase 2).
///
/// Combines `EngineState`, Win32/UIA backends, pooled WGC/PrintWindow capture,
/// virtual cursor overlay, global emergency-stop hotkey, non-blocking human-priority
/// monitor, dialog discovery, and optional JSONL audit logging.
pub struct Win32Runtime {
    state: Arc<Mutex<EngineState>>,
    emergency_flag: Arc<AtomicBool>,
    backends: Vec<Box<dyn InputBackend>>,
    capture_pool: Arc<WgcSessionPool>,
    overlay: Option<Arc<OverlayManager>>,
    hotkey: Option<EmergencyStopHotkey>,
    _human_monitor: Option<HumanPriorityMonitor>,
    audit_file: Option<Mutex<PathBuf>>,
}

impl Win32Runtime {
    pub fn new(config: RuntimeConfig) -> Self {
        init_dpi_awareness();
        let mut engine = EngineState::new(config.mode);
        engine.set_default_resume_policy(config.default_resume_policy);
        engine.set_dialog_policy(config.dialog_inheritance);
        let state = Arc::new(Mutex::new(engine));
        let emergency_flag = Arc::new(AtomicBool::new(false));
        let backends: Vec<Box<dyn InputBackend>> = vec![
            Box::new(Win32MessageBackend::new()),
            Box::new(UiAutomationBackend::new()),
        ];
        let capture_pool = Arc::new(WgcSessionPool::new(
            config.wgc_pool_max_sessions,
            Duration::from_secs(config.wgc_pool_idle_ttl_secs),
        ));
        let overlay = if config.enable_overlay {
            Some(Arc::new(OverlayManager::start()))
        } else {
            None
        };

        let hotkey = if config.enable_hotkey {
            let state_cb = Arc::clone(&state);
            let overlay_cb = overlay.as_ref().map(Arc::clone);
            Some(EmergencyStopHotkey::start(
                config.hotkey,
                Arc::clone(&emergency_flag),
                move |reason| {
                    let releases = if let Ok(mut st) = state_cb.lock() {
                        st.trigger_emergency_stop(reason)
                    } else {
                        Vec::new()
                    };
                    release_held_inputs_safely(&releases);
                    if let (Some(ov), Ok(st)) = (overlay_cb.as_ref(), state_cb.lock()) {
                        ov.sync_cursors(st.cursors());
                    }
                },
            ))
        } else {
            None
        };

        let human_monitor = if config.enable_human_monitor {
            let state_hm = Arc::clone(&state);
            let overlay_hm = overlay.as_ref().map(Arc::clone);
            Some(HumanPriorityMonitor::start(
                Arc::clone(&state),
                Duration::from_millis(50),
                move || {
                    if let (Some(ov), Ok(st)) = (overlay_hm.as_ref(), state_hm.lock()) {
                        ov.sync_cursors(st.cursors());
                    }
                },
            ))
        } else {
            None
        };

        let audit_file = config.audit_log_path.map(Mutex::new);

        Self {
            state,
            emergency_flag,
            backends,
            capture_pool,
            overlay,
            hotkey,
            _human_monitor: human_monitor,
            audit_file,
        }
    }

    pub fn is_hotkey_registered(&self) -> bool {
        self.hotkey
            .as_ref()
            .is_some_and(EmergencyStopHotkey::is_registered)
    }

    pub fn overlay_stats(&self) -> Option<OverlayStats> {
        self.overlay.as_deref().map(OverlayManager::stats)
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

    pub fn wgc_pool_active_sessions(&self) -> usize {
        self.capture_pool.active_session_count()
    }

    pub fn invalidate_capture_session(&self, window_id: WindowId) {
        self.capture_pool.invalidate(window_id);
    }

    pub fn set_cursor_activity(&self, cursor_id: &str, label: &str) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(cur) = st.get_cursor_mut(cursor_id) {
                cur.activity_label = label.to_string();
            }
        }
        self.sync_overlay();
    }

    pub fn set_dialog_policy(&self, policy: DialogInheritancePolicy) {
        self.state.lock().unwrap().set_dialog_policy(policy);
    }

    pub fn set_resume_policy(&self, agent_id: Option<&str>, policy: ResumePolicy) {
        let mut st = self.state.lock().unwrap();
        match agent_id {
            Some(aid) => st.set_agent_resume_policy(aid, policy),
            None => st.set_default_resume_policy(policy),
        }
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
            .as_deref()
            .map(OverlayManager::overlay_hwnds)
            .unwrap_or_default()
    }

    fn write_audit_jsonl(&self, entry: &AuditEntry) {
        let Some(ref path_lock) = self.audit_file else {
            return;
        };
        if let Ok(path) = path_lock.lock() {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&*path) {
                if let Ok(line) = serde_json::to_string(entry) {
                    let _ = writeln!(f, "{line}");
                }
            }
        }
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
        release_held_inputs_safely(&[release]);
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

    /// Acquires a typed resource lock with `FailFast` or `WaitTimeout` + cycle detection (FR-016/017).
    pub fn acquire_resource(
        &self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
        wait_policy: LockWaitPolicy,
    ) -> Result<LockGrant, CoreError> {
        self.check_emergency_atomic()?;
        let deadline = match wait_policy {
            LockWaitPolicy::FailFast => None,
            LockWaitPolicy::WaitTimeout { timeout_ms } => {
                Some(Instant::now() + Duration::from_millis(timeout_ms))
            }
        };

        loop {
            self.check_emergency_atomic()?;
            let res = {
                let mut st = self.state.lock().unwrap();
                let attempt = st.acquire_resource(agent_id, resource.clone(), lock_mode);
                if matches!(attempt, Err(CoreError::ResourceLocked { .. })) && deadline.is_some() {
                    // Register wait-for edge and detect deadlocks before sleeping.
                    st.register_resource_wait(agent_id, &resource)?;
                }
                attempt
            };

            match res {
                Ok(grant) => return Ok(grant),
                Err(err @ CoreError::ResourceLocked { .. }) => {
                    let Some(end) = deadline else {
                        return Err(err);
                    };
                    if Instant::now() >= end {
                        self.state.lock().unwrap().clear_resource_wait(agent_id);
                        return Err(err);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(other) => {
                    self.state.lock().unwrap().clear_resource_wait(agent_id);
                    return Err(other);
                }
            }
        }
    }

    pub fn release_resource(&self, agent_id: &str, resource: &ResourceKind) -> bool {
        self.state
            .lock()
            .unwrap()
            .release_resource(agent_id, resource)
    }

    pub fn list_locks(&self) -> Vec<LockGrant> {
        self.state.lock().unwrap().list_locks()
    }

    pub fn acquire_window(
        &self,
        agent_id: &str,
        window_id: WindowId,
        cursor_id: Option<&str>,
    ) -> Result<WindowInfo, CoreError> {
        self.acquire_window_opts(agent_id, window_id, cursor_id, false)
    }

    pub fn acquire_window_opts(
        &self,
        agent_id: &str,
        window_id: WindowId,
        cursor_id: Option<&str>,
        lock_process: bool,
    ) -> Result<WindowInfo, CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.state
            .lock()
            .unwrap()
            .acquire_window_opts(agent_id, &live, cursor_id, lock_process)?;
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

    /// Discovers owned dialogs/popups for `parent_window_id` and evaluates inheritance eligibility (FR-015).
    pub fn list_dialogs(&self, parent_window_id: WindowId) -> Result<Vec<DialogInfo>, CoreError> {
        let parent = self.resolve_window(parent_window_id)?;
        let policy = self.state.lock().unwrap().dialog_policy();
        Ok(discover_owned_dialogs(&parent, policy))
    }

    /// Attempts to inherit operational ownership of a non-elevated dialog owned by `parent_window_id` (FR-015).
    pub fn inherit_dialog(
        &self,
        agent_id: &str,
        parent_window_id: WindowId,
        dialog_window_id: WindowId,
        cursor_id: Option<&str>,
    ) -> Result<WindowInfo, CoreError> {
        self.check_emergency_atomic()?;
        let dialogs = self.list_dialogs(parent_window_id)?;
        let dialog = dialogs
            .into_iter()
            .find(|d| d.window_id == dialog_window_id)
            .ok_or_else(|| CoreError::DialogInheritanceDenied {
                parent_window: parent_window_id,
                dialog_window: dialog_window_id,
                reason: "dialog not found among windows owned by parent".into(),
            })?;
        let dialog_win = self.resolve_window(dialog_window_id)?;
        self.state.lock().unwrap().inherit_dialog(
            agent_id,
            parent_window_id,
            &dialog,
            &dialog_win,
            cursor_id,
        )?;
        self.sync_overlay();
        self.resolve_window(dialog_window_id)
    }

    /// Evaluates an explicit human activity sample (deterministic entrypoint for FR-018 tests).
    pub fn inject_human_sample(&self, sample: HumanActivitySample) -> Vec<PreemptionTransition> {
        let acquired = self.state.lock().unwrap().acquired_windows();
        let mut live_targets = Vec::with_capacity(acquired.len());
        for (agent_id, wid) in acquired {
            if let Ok(info) = self.resolve_window(wid) {
                live_targets.push((
                    agent_id,
                    AcquiredWindowTarget {
                        window_id: wid,
                        window_rect: info.window_rect,
                        visible: info.visible,
                        minimized: info.minimized,
                    },
                ));
            }
        }
        let transitions = self
            .state
            .lock()
            .unwrap()
            .process_human_sample(sample, &live_targets);
        if !transitions.is_empty() {
            self.sync_overlay();
        }
        transitions
    }

    /// Cleans up all locks, owned windows, cursors, and held buttons/keys for an agent (FR-019).
    pub fn cleanup_agent(&self, agent_id: &str, reason: &str) -> usize {
        let releases = self.state.lock().unwrap().cleanup_agent(agent_id, reason);
        let count = releases.len();
        release_held_inputs_safely(&releases);
        self.sync_overlay();
        count
    }

    /// Cleans up all locks, ownership, capture sessions, and held inputs when a target window closes (FR-019).
    pub fn cleanup_closed_window(&self, window_id: WindowId) -> usize {
        self.capture_pool.invalidate(window_id);
        let releases = self
            .state
            .lock()
            .unwrap()
            .cleanup_closed_window(window_id);
        let count = releases.len();
        release_held_inputs_safely(&releases);
        self.sync_overlay();
        count
    }

    /// Captures a screenshot via the pooled WGC session (with WARP + PrintWindow fallback)
    /// and registers `SnapshotMeta` for stale-click validation (FR-009 / FR-010).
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

        let mut res = self.capture_pool.capture(live.as_ref(), &target, &options);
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

    /// Authorizes, executes, optionally verifies before/after UI+pixel state, updates cursor/overlay, and audits an action.
    pub fn execute_action(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        action: InputAction,
        snapshot_id: Option<&str>,
        verify_outcome: bool,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_action_with_label(
            agent_id,
            cursor_id,
            window_id,
            action,
            snapshot_id,
            verify_outcome,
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
        verify_outcome: bool,
        activity_label: Option<&str>,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.check_emergency_atomic()?;
        let live = match self.resolve_window(window_id) {
            Ok(w) => w,
            Err(CoreError::WindowNotFound { .. }) => {
                // Target window closed mid-operation -> clean up locks/drag/buttons (FR-019).
                self.cleanup_closed_window(window_id);
                return Err(CoreError::WindowNotFound { window_id });
            }
            Err(e) => return Err(e),
        };

        // Central authorization + stale snapshot validation.
        let (mode, task_id) = {
            let mut st = self.state.lock().unwrap();
            if let Err(err) = st.authorize_action(agent_id, cursor_id, &live, &action, snapshot_id)
            {
                let entry = st.record_audit(
                    agent_id,
                    None,
                    Some(window_id),
                    &action,
                    None,
                    VerificationStatus::Denied {
                        reason: err.to_string(),
                    },
                    0.0,
                    false,
                    Some(err.to_string()),
                );
                drop(st);
                self.write_audit_jsonl(&entry);
                return Err(err);
            }
            st.emit_event(EngineEvent::ActionStarted {
                agent_id: agent_id.to_string(),
                cursor_id: cursor_id.to_string(),
                window_id,
                action: action.name().to_string(),
            });
            let tid = st.get_cursor(cursor_id).and_then(|c| c.task_id.clone());
            (st.mode(), tid)
        };

        // Detect UIA IsPassword before logging sensitive text/values (FR-029/030).
        let is_password = match &action {
            InputAction::TypeText { sensitive, .. } => {
                *sensitive || UiAutomationBackend::window_has_password_edit(&live)
            }
            InputAction::InvokeElement {
                element_id,
                element_action: crunch_mouse_core::ElementAction::SetValue { .. },
            } => UiAutomationBackend::is_password_element(&live, element_id),
            _ => false,
        };

        // Lightweight before-state capture when outcome verification is requested (FR-012).
        let roi = action_client_roi(&action, &live);
        let (before_uia, before_pix) = if verify_outcome {
            (
                UiAutomationBackend::compute_tree_digest(&live),
                self.capture_pool.capture_roi_digest(&live, roi),
            )
        } else {
            (None, None)
        };

        // Re-check emergency stop latch immediately before dispatching OS events.
        self.check_emergency_atomic()?;

        let exec_res = BackendSelector::execute_with_fallback(&self.backends, mode, &live, &action);
        let mut outcome = match exec_res {
            Ok(out) => out,
            Err(err) => {
                let entry = {
                    let mut st = self.state.lock().unwrap();
                    st.emit_event(EngineEvent::ActionFailed {
                        agent_id: agent_id.to_string(),
                        window_id: Some(window_id),
                        action: action.name().to_string(),
                        error: err.to_string(),
                    });
                    st.record_audit(
                        agent_id,
                        task_id,
                        Some(window_id),
                        &action,
                        None,
                        VerificationStatus::Failed {
                            error: err.to_string(),
                        },
                        0.0,
                        is_password,
                        Some(err.to_string()),
                    )
                };
                self.write_audit_jsonl(&entry);
                return Err(err);
            }
        };

        // Compare after-state against before-state (never claim Verified without observed evidence, FR-012).
        if verify_outcome && !matches!(outcome.verification, VerificationStatus::Verified { .. }) {
            // Brief yield so the target app message loop can repaint/update UIA state.
            thread::sleep(Duration::from_millis(25));
            let after_uia = UiAutomationBackend::compute_tree_digest(&live);
            let after_pix = self.capture_pool.capture_roi_digest(&live, roi);

            if before_uia.is_some() && after_uia.is_some() && before_uia != after_uia {
                outcome.verification = VerificationStatus::Verified {
                    evidence: "uia_tree_digest_changed".into(),
                };
            } else if before_pix.is_some() && after_pix.is_some() && before_pix != after_pix {
                outcome.verification = VerificationStatus::Verified {
                    evidence: "pixel_roi_digest_changed".into(),
                };
            } else {
                outcome.verification = VerificationStatus::Unverified {
                    reason: "dispatched cleanly; no observable UIA or pixel-ROI delta detected"
                        .into(),
                };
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

        let entry = {
            let mut st = self.state.lock().unwrap();
            let label = activity_label.unwrap_or_else(|| action.name());
            st.apply_cursor_update(cursor_id, desktop_pos, &action, label);
            st.emit_event(EngineEvent::ActionEnded {
                agent_id: agent_id.to_string(),
                cursor_id: cursor_id.to_string(),
                window_id,
                action: action.name().to_string(),
                backend: Some(outcome.backend),
                verification: outcome.verification.clone(),
            });
            st.record_audit(
                agent_id,
                task_id,
                Some(window_id),
                &action,
                Some(outcome.backend),
                outcome.verification.clone(),
                outcome.latency_ms,
                is_password,
                None,
            )
        };
        self.write_audit_jsonl(&entry);
        self.sync_overlay();
        Ok(outcome)
    }

    pub fn get_state(&self) -> EngineSnapshot {
        self.state.lock().unwrap().snapshot()
    }

    pub fn get_events(&self, since_seq: Option<u64>, limit: usize) -> Vec<EventRecord> {
        self.state.lock().unwrap().events_since(since_seq, limit)
    }

    pub fn get_audit_log(&self, since_seq: Option<u64>, limit: usize) -> Vec<AuditEntry> {
        self.state.lock().unwrap().audit_entries(since_seq, limit)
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
        release_held_inputs_safely(&releases);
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

/// Computes a tight client-relative ROI around pointer actions for fast pixel-delta verification (FR-012).
fn action_client_roi(action: &InputAction, live: &WindowInfo) -> Option<RectI32> {
    let cw = live.client_rect.width().max(1);
    let ch = live.client_rect.height().max(1);
    let pad = 64;
    match action {
        InputAction::Click { x, y, .. }
        | InputAction::DoubleClick { x, y, .. }
        | InputAction::MouseDown { x, y, .. }
        | InputAction::MouseUp { x, y, .. }
        | InputAction::Move { x, y }
        | InputAction::Scroll { x, y, .. } => Some(RectI32::new(
            (*x - pad).max(0),
            (*y - pad).max(0),
            (*x + pad).min(cw),
            (*y + pad).min(ch),
        )),
        InputAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            ..
        } => Some(RectI32::new(
            (*from_x).min(*to_x).saturating_sub(pad).max(0),
            (*from_y).min(*to_y).saturating_sub(pad).max(0),
            (*from_x).max(*to_x).saturating_add(pad).min(cw),
            (*from_y).max(*to_y).saturating_add(pad).min(ch),
        )),
        _ => None, // Full window surface for TypeText / PressKey / InvokeElement
    }
}

/// Safely dispatches synthetic button-up/key-up ONLY if the target `WindowId` is still live and verified (FR-019).
fn release_held_inputs_safely(releases: &[HeldInputRelease]) {
    for rel in releases {
        let Some(win_id) = rel.target_window else {
            continue;
        };
        // Verify HWND + PID + process creation time still match before sending release messages!
        let Some(live) = resolve_window_id(win_id, &|_| None) else {
            continue;
        };
        let client_x = (rel.position.x - live.client_rect.left).max(0);
        let client_y = (rel.position.y - live.client_rect.top).max(0);
        Win32MessageBackend::release_held_inputs(
            live.hwnd,
            client_x,
            client_y,
            &rel.pressed_buttons,
            &rel.held_keys,
        );
    }
}
