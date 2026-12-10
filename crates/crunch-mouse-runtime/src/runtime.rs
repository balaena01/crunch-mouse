use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    compute_image_diff, is_entry_redacted, AcquiredWindowTarget, AdapterInfo, AdapterRegistry,
    AgentPermissions, AllowedOp, AppAdapter, AppAdapterBackend, AuditEntry, BackendCapabilities,
    BackendSelector, CaptureResult, CaptureStatus, CaptureTarget, CharacterProfile,
    CoordinateContext, CoordinateSpace, CoreError, CursorColor, CursorStatus, DialogInfo,
    DialogInheritancePolicy, EngineEvent, EngineSnapshot, EngineState, EventRecord,
    ExecutionOutcome, HandoffOutcome, HumanActivitySample, InputAction, InputBackend,
    KernelAgentStatus, KernelDecision, KernelGate, KernelMode, KernelRequest, KernelResource,
    KernelStatus, LockGrant, LockMode, LockWaitPolicy, OperationMode, PointF64, PointI32,
    PreemptionTransition, RectI32, ReplayMode, ReplayStepResult, ReplayStepStatus, ReplaySummary,
    ResourceKind, ResumePolicy, RustMirrorGate, UiTreeSnapshot, VerificationStatus, VirtualCursor,
    WindowId, WindowInfo,
};

use crate::app_adapter::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
use crate::cdp::{CdpBackend, CdpEndpointConfig};
use crate::image_ops::{fnv1a_64, CaptureOptions};
use crate::lean_kernel::build_kernel_gate;
use crate::platform::{
    HotkeyConfig, HotkeyHost, OverlayHost, OverlayStats, PlatformBackend, PlatformCapabilities,
};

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
    /// Explicit path to `crunch-mouse-kernel[.exe]` (overrides env & auto-discovery).
    pub kernel_path: Option<PathBuf>,
    /// If true, forces `RustMirrorGate` even if a compiled Lean 4 kernel binary is present.
    pub disable_lean_kernel: bool,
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
            kernel_path: None,
            disable_lean_kernel: false,
        }
    }
}

/// OS-independent polling handle for human-priority preemption & closed-window cleanup (FR-018/019).
struct HumanMonitorWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HumanMonitorWorker {
    fn start<B, F>(
        backend: Arc<B>,
        state: Arc<Mutex<EngineState>>,
        poll_interval: Duration,
        on_state_change: F,
    ) -> Self
    where
        B: PlatformBackend,
        F: Fn(&[PreemptionTransition], &[(String, WindowId)]) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("crunch-mouse-human-monitor".into())
            .spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let (acquired, has_paused) = state
                        .lock()
                        .map(|st| (st.acquired_windows(), st.has_human_paused_agents()))
                        .unwrap_or_default();

                    if !acquired.is_empty() || has_paused {
                        let sample = backend.sample_human_activity();
                        let mut live_targets = Vec::with_capacity(acquired.len());
                        let mut closed_windows: Vec<(String, WindowId)> = Vec::new();

                        for (agent_id, wid) in acquired {
                            if !backend.is_window_alive(wid) {
                                closed_windows.push((agent_id, wid));
                                continue;
                            }
                            if let Some(info) = backend.resolve_window(wid, &|_| None) {
                                live_targets.push((
                                    agent_id,
                                    AcquiredWindowTarget {
                                        window_id: wid,
                                        window_rect: info.window_rect,
                                        visible: info.visible,
                                        minimized: info.minimized,
                                    },
                                ));
                            } else {
                                closed_windows.push((agent_id, wid));
                            }
                        }

                        let mut transitions = Vec::new();
                        if let Ok(mut st) = state.lock() {
                            for &(_, wid) in &closed_windows {
                                let _ = st.cleanup_closed_window(wid);
                            }
                            transitions = st.process_human_sample(sample, &live_targets);
                        }
                        if !transitions.is_empty() || !closed_windows.is_empty() {
                            on_state_change(&transitions, &closed_windows);
                        }
                    }

                    thread::sleep(poll_interval);
                }
            })
            .ok();

        Self { stop, handle }
    }
}

impl Drop for HumanMonitorWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Factory trait allowing `MouseRuntime::<B>::new(config)` to construct a platform backend
/// directly from `RuntimeConfig` (e.g. `Win32Runtime::new(config)`).
pub trait ConfigurableBackend: PlatformBackend + Sized {
    fn from_runtime_config(config: &RuntimeConfig) -> Self;
}

impl<B: ConfigurableBackend> MouseRuntime<B> {
    pub fn new(config: RuntimeConfig) -> Self {
        let backend = B::from_runtime_config(&config);
        Self::with_backend(backend, config)
    }
}

/// Cross-platform Multi-Agent Computer Use engine runtime parameterized by `PlatformBackend`.
///
/// Gates all state-mutating operations, lock transitions, GM assignments, and atomic
/// handoffs through the formally verified Lean 4 action kernel (`LeanKernelGate`, with
/// `RustMirrorGate` fallback) before dispatching to any OS backend.
pub struct MouseRuntime<B: PlatformBackend> {
    backend: Arc<B>,
    state: Arc<Mutex<EngineState>>,
    emergency_flag: Arc<AtomicBool>,
    kernel_gate: Arc<dyn KernelGate>,
    kernel_registered_agents: Mutex<HashSet<String>>,
    adapter_registry: Arc<AdapterRegistry>,
    cdp_backend: CdpBackend,
    backends: Vec<Box<dyn InputBackend>>,
    overlay: Option<Arc<dyn OverlayHost>>,
    hotkey: Option<Box<dyn HotkeyHost>>,
    _human_monitor: Option<HumanMonitorWorker>,
    audit_file: Option<Mutex<PathBuf>>,
}

impl<B: PlatformBackend> MouseRuntime<B> {
    pub fn with_backend(backend: B, config: RuntimeConfig) -> Self {
        let backend = Arc::new(backend);
        backend.init();

        let kernel_gate: Arc<dyn KernelGate> = if config.disable_lean_kernel {
            Arc::new(RustMirrorGate::new(config.mode))
        } else {
            build_kernel_gate(config.kernel_path.as_deref(), config.mode)
        };

        let mut engine = EngineState::new(config.mode);
        engine.set_kernel_mode(kernel_gate.mode());
        engine.set_default_resume_policy(config.default_resume_policy);
        engine.set_dialog_policy(config.dialog_inheritance);
        let state = Arc::new(Mutex::new(engine));
        let emergency_flag = Arc::new(AtomicBool::new(false));
        let adapter_registry = Arc::new(AdapterRegistry::new());
        let cdp_backend = CdpBackend::with_probe(backend.side_effect_probe());

        let mut backends: Vec<Box<dyn InputBackend>> = vec![
            Box::new(AppAdapterBackend::new(Arc::clone(&adapter_registry))),
            Box::new(cdp_backend.clone()),
        ];
        backends.extend(backend.native_input_backends());

        let overlay = if config.enable_overlay {
            backend.start_overlay()
        } else {
            None
        };

        let hotkey = if config.enable_hotkey {
            let state_cb = Arc::clone(&state);
            let overlay_cb = overlay.as_ref().map(Arc::clone);
            let kernel_cb = Arc::clone(&kernel_gate);
            let backend_cb = Arc::clone(&backend);
            backend.start_hotkey(
                config.hotkey,
                Arc::clone(&emergency_flag),
                Arc::new(move |reason| {
                    let _ = kernel_cb.check_step(&KernelRequest::EmergencyStop {
                        reason: reason.to_string(),
                    });
                    let releases = if let Ok(mut st) = state_cb.lock() {
                        st.trigger_emergency_stop(reason)
                    } else {
                        Vec::new()
                    };
                    backend_cb.release_held_inputs(&releases);
                    if let (Some(ov), Ok(st)) = (overlay_cb.as_ref(), state_cb.lock()) {
                        ov.sync_cursors(st.cursors());
                    }
                }),
            )
        } else {
            None
        };

        let human_monitor = if config.enable_human_monitor && backend.supports_human_monitor() {
            let state_hm = Arc::clone(&state);
            let overlay_hm = overlay.as_ref().map(Arc::clone);
            let kernel_hm = Arc::clone(&kernel_gate);
            let prev_paused: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
            Some(HumanMonitorWorker::start(
                Arc::clone(&backend),
                Arc::clone(&state),
                Duration::from_millis(50),
                move |transitions, closed_windows| {
                    for (owner, wid) in closed_windows {
                        let _ = kernel_hm.check_step(&KernelRequest::ReleaseResource {
                            agent_id: owner.clone(),
                            resource: KernelResource::Window {
                                window_id: wid.canonical(),
                            },
                        });
                    }

                    let mut synced_agents = HashSet::new();
                    for tr in transitions {
                        match tr {
                            PreemptionTransition::PausedByHuman { agent_id, .. } => {
                                let _ = kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                    agent_id: agent_id.clone(),
                                    to_status: KernelAgentStatus::PausedByHuman,
                                });
                                synced_agents.insert(agent_id.clone());
                            }
                            PreemptionTransition::AutoResumed { agent_id, .. } => {
                                let _ = kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                    agent_id: agent_id.clone(),
                                    to_status: KernelAgentStatus::Idle,
                                });
                                synced_agents.insert(agent_id.clone());
                            }
                            PreemptionTransition::AbortedByHuman { agent_id, .. } => {
                                let _ = kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                    agent_id: agent_id.clone(),
                                    to_status: KernelAgentStatus::Stopped,
                                });
                                synced_agents.insert(agent_id.clone());
                            }
                        }
                    }

                    if let Ok(st) = state_hm.lock() {
                        let snap = st.snapshot();
                        let mut cur_paused = HashSet::new();
                        for rec in &snap.human_paused_agents {
                            cur_paused.insert(rec.agent_id.clone());
                            if !synced_agents.contains(&rec.agent_id) {
                                let target_st = if rec.aborted {
                                    KernelAgentStatus::Stopped
                                } else {
                                    KernelAgentStatus::PausedByHuman
                                };
                                let _ = kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                    agent_id: rec.agent_id.clone(),
                                    to_status: target_st,
                                });
                            }
                        }

                        if let Ok(mut prev) = prev_paused.lock() {
                            for old_agent in prev.iter() {
                                if !cur_paused.contains(old_agent)
                                    && !synced_agents.contains(old_agent)
                                    && st.is_agent_active_for_kernel(old_agent)
                                {
                                    let _ =
                                        kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                            agent_id: old_agent.clone(),
                                            to_status: KernelAgentStatus::Idle,
                                        });
                                }
                            }
                            *prev = cur_paused;
                        }

                        if let Some(ov) = overlay_hm.as_ref() {
                            ov.sync_cursors(st.cursors());
                        }
                    }
                },
            ))
        } else {
            None
        };

        let audit_file = config.audit_log_path.map(Mutex::new);

        Self {
            backend,
            state,
            emergency_flag,
            kernel_gate,
            kernel_registered_agents: Mutex::new(HashSet::new()),
            adapter_registry,
            cdp_backend,
            backends,
            overlay,
            hotkey,
            _human_monitor: human_monitor,
            audit_file,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn platform_name(&self) -> &'static str {
        self.backend.platform_name()
    }

    pub fn platform_capabilities(&self) -> PlatformCapabilities {
        self.backend.platform_capabilities()
    }

    /// Registers a loopback-only CDP endpoint (Chrome/Edge/VS Code/Electron) for non-interfering input & capture (Phase 4).
    pub fn register_cdp_endpoint(
        &self,
        cfg: CdpEndpointConfig,
    ) -> Result<CdpEndpointConfig, CoreError> {
        self.cdp_backend.register_endpoint(cfg)
    }

    pub fn list_cdp_endpoints(&self) -> Vec<CdpEndpointConfig> {
        self.cdp_backend.list_endpoints()
    }

    /// Registers any pluggable `AppAdapter` implementation (Phase 4).
    pub fn register_adapter(&self, adapter: Arc<dyn AppAdapter>) -> AdapterInfo {
        let info = adapter.info();
        self.adapter_registry.register(adapter);
        info
    }

    /// Registers a loopback JSON-RPC 2.0 application adapter (e.g., Blender IPC bridge) (Phase 4).
    pub fn register_jsonrpc_adapter(
        &self,
        cfg: JsonRpcAppAdapterConfig,
    ) -> Result<AdapterInfo, CoreError> {
        let adapter = Arc::new(JsonRpcAppAdapter::with_probe(
            cfg,
            self.backend.side_effect_probe(),
        )?);
        Ok(self.register_adapter(adapter))
    }

    pub fn list_adapters(&self) -> Vec<AdapterInfo> {
        self.adapter_registry.list()
    }

    pub fn kernel_mode(&self) -> KernelMode {
        self.kernel_gate.mode()
    }

    pub fn kernel_status(&self) -> KernelStatus {
        self.kernel_gate.status()
    }

    pub fn kernel_gate(&self) -> &dyn KernelGate {
        self.kernel_gate.as_ref()
    }

    fn gate_step(&self, op: &str, req: KernelRequest) -> Result<(), CoreError> {
        match self.kernel_gate.check_step(&req)? {
            KernelDecision::Accept => Ok(()),
            KernelDecision::Reject { reason } => Err(CoreError::KernelRejected {
                operation: op.to_string(),
                reason,
            }),
        }
    }

    fn ensure_agent_registered_in_kernel(
        &self,
        agent_id: &str,
        permissions: Option<&AgentPermissions>,
    ) -> Result<(), CoreError> {
        let mut set = self.kernel_registered_agents.lock().unwrap();
        let force_update = permissions.is_some();
        if force_update || !set.contains(agent_id) {
            let (allow_all_windows, allowed_windows) = match permissions
                .and_then(|p| p.allowed_windows.as_ref())
            {
                Some(list) => (false, list.iter().map(WindowId::canonical).collect()),
                None => (true, Vec::new()),
            };
            self.gate_step(
                "register_agent",
                KernelRequest::RegisterAgent {
                    agent_id: agent_id.to_string(),
                    allow_all_windows,
                    allowed_windows,
                },
            )?;
            set.insert(agent_id.to_string());
        }
        Ok(())
    }

    pub fn is_hotkey_registered(&self) -> bool {
        self.hotkey.as_deref().is_some_and(HotkeyHost::is_registered)
    }

    pub fn overlay_stats(&self) -> Option<OverlayStats> {
        self.overlay.as_deref().map(OverlayHost::stats)
    }

    pub fn overlay_hwnds(&self) -> HashSet<u64> {
        self.exclude_window_ids()
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.emergency_flag.load(Ordering::SeqCst)
    }

    pub fn sync_overlay_now(&self) {
        self.sync_overlay();
    }

    pub fn active_capture_sessions(&self) -> usize {
        self.backend.active_capture_sessions()
    }

    pub fn wgc_pool_active_sessions(&self) -> usize {
        self.backend.active_capture_sessions()
    }

    pub fn invalidate_capture_session(&self, window_id: WindowId) {
        self.backend.invalidate_capture_session(window_id);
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

    fn exclude_window_ids(&self) -> HashSet<u64> {
        self.overlay
            .as_deref()
            .map(OverlayHost::overlay_window_ids)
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
        let exclude = self.exclude_window_ids();
        self.backend.list_windows(include_invisible, &exclude, &|wid| {
            owners
                .as_ref()
                .and_then(|st| st.owner_of(wid).map(str::to_string))
        })
    }

    /// Resolves a `WindowId` verifying handle + PID + process creation time (FR-013).
    pub fn resolve_window(&self, window_id: WindowId) -> Result<WindowInfo, CoreError> {
        let owners = self.state.lock().ok();
        self.backend
            .resolve_window(window_id, &|wid| {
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
        self.create_cursor_with_profile(agent_id, color, permissions, task_id, None, None)
    }

    pub fn create_cursor_with_profile(
        &self,
        agent_id: &str,
        color: Option<CursorColor>,
        permissions: Option<AgentPermissions>,
        task_id: Option<String>,
        character: Option<CharacterProfile>,
        task_progress: Option<u8>,
    ) -> Result<VirtualCursor, CoreError> {
        self.check_emergency_atomic()?;
        self.ensure_agent_registered_in_kernel(agent_id, permissions.as_ref())?;
        let cursor = self.state.lock().unwrap().create_cursor_with_profile(
            agent_id,
            color,
            permissions,
            task_id,
            character,
            task_progress,
        )?;
        self.sync_overlay();
        Ok(cursor)
    }

    pub fn destroy_cursor(&self, cursor_id: &str) -> Result<(), CoreError> {
        let release = self.state.lock().unwrap().destroy_cursor(cursor_id)?;
        self.backend.release_held_inputs(&[release]);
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

    /// Acquires a typed resource lock with `FailFast` or `WaitTimeout` + cycle detection (FR-016/017/020).
    pub fn acquire_resource(
        &self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
        wait_policy: LockWaitPolicy,
    ) -> Result<LockGrant, CoreError> {
        self.check_emergency_atomic()?;
        self.ensure_agent_registered_in_kernel(agent_id, None)?;
        let deadline = match wait_policy {
            LockWaitPolicy::FailFast => None,
            LockWaitPolicy::WaitTimeout { timeout_ms } => {
                Some(Instant::now() + Duration::from_millis(timeout_ms))
            }
        };

        loop {
            self.check_emergency_atomic()?;
            let k_res = KernelResource::from(&resource);
            let k_dec = self.kernel_gate.check_step(&KernelRequest::AcquireResource {
                agent_id: agent_id.to_string(),
                resource: k_res.clone(),
                lock_mode,
            })?;

            let res = {
                let mut st = self.state.lock().unwrap();
                match k_dec {
                    KernelDecision::Accept => {
                        st.acquire_resource(agent_id, resource.clone(), lock_mode)
                    }
                    KernelDecision::Reject { reason } => {
                        let engine_err =
                            st.acquire_resource(agent_id, resource.clone(), lock_mode);
                        match engine_err {
                            Err(e) => Err(e),
                            Ok(_) => {
                                let _ = st.release_resource(agent_id, &resource);
                                Err(CoreError::KernelRejected {
                                    operation: "acquire_resource".into(),
                                    reason,
                                })
                            }
                        }
                    }
                }
            };

            match res {
                Ok(grant) => return Ok(grant),
                Err(err @ CoreError::ResourceLocked { .. }) => {
                    let Some(end) = deadline else {
                        return Err(err);
                    };
                    self.gate_step(
                        "register_wait",
                        KernelRequest::RegisterWait {
                            agent_id: agent_id.to_string(),
                            resource: k_res,
                        },
                    )?;
                    self.state
                        .lock()
                        .unwrap()
                        .register_resource_wait(agent_id, &resource)?;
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
        let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
            agent_id: agent_id.to_string(),
            resource: KernelResource::from(resource),
        });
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
        self.ensure_agent_registered_in_kernel(agent_id, None)?;

        let win_kres = KernelResource::Window {
            window_id: window_id.canonical(),
        };
        let k_dec = self.kernel_gate.check_step(&KernelRequest::AcquireResource {
            agent_id: agent_id.to_string(),
            resource: win_kres.clone(),
            lock_mode: LockMode::ExclusiveWrite,
        })?;
        if let KernelDecision::Reject { reason } = k_dec {
            let mut st = self.state.lock().unwrap();
            st.acquire_window_opts(agent_id, &live, cursor_id, lock_process)?;
            let _ = st.release_window(agent_id, window_id);
            return Err(CoreError::KernelRejected {
                operation: "acquire_window".into(),
                reason,
            });
        }

        if lock_process {
            let proc_kres = KernelResource::Process { pid: live.pid };
            if let Err(err) = self.gate_step(
                "acquire_process",
                KernelRequest::AcquireResource {
                    agent_id: agent_id.to_string(),
                    resource: proc_kres,
                    lock_mode: LockMode::ExclusiveWrite,
                },
            ) {
                let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
                    agent_id: agent_id.to_string(),
                    resource: win_kres,
                });
                return Err(err);
            }
        }

        if let Err(err) = self
            .state
            .lock()
            .unwrap()
            .acquire_window_opts(agent_id, &live, cursor_id, lock_process)
        {
            let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
                agent_id: agent_id.to_string(),
                resource: win_kres,
            });
            return Err(err);
        }

        self.sync_overlay();
        self.resolve_window(window_id)
    }

    pub fn release_window(&self, agent_id: &str, window_id: WindowId) -> Result<(), CoreError> {
        self.state
            .lock()
            .unwrap()
            .release_window(agent_id, window_id)?;
        let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
            agent_id: agent_id.to_string(),
            resource: KernelResource::Window {
                window_id: window_id.canonical(),
            },
        });
        self.sync_overlay();
        Ok(())
    }

    /// GM/coordinator window assignment with task/character branding (Phase 3).
    #[allow(clippy::too_many_arguments)]
    pub fn assign_window(
        &self,
        agent_id: &str,
        window_id: WindowId,
        task_id: Option<String>,
        permissions: Option<AgentPermissions>,
        character: Option<CharacterProfile>,
        color: Option<CursorColor>,
        auto_create_cursor: bool,
    ) -> Result<(VirtualCursor, WindowInfo), CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.ensure_agent_registered_in_kernel(agent_id, permissions.as_ref())?;
        if self.state.lock().unwrap().is_agent_active_for_kernel(agent_id) {
            let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
                agent_id: agent_id.to_string(),
                to_status: KernelAgentStatus::Idle,
            });
        }
        self.gate_step(
            "assign_window",
            KernelRequest::AssignWindow {
                agent_id: agent_id.to_string(),
                window_id: window_id.canonical(),
            },
        )?;

        let cursor = match self.state.lock().unwrap().assign_window(
            agent_id,
            &live,
            task_id,
            permissions,
            character,
            color,
            auto_create_cursor,
        ) {
            Ok(c) => c,
            Err(err) => {
                let _ = self.kernel_gate.check_step(&KernelRequest::UnassignWindow {
                    agent_id: agent_id.to_string(),
                    window_id: window_id.canonical(),
                });
                return Err(err);
            }
        };

        self.sync_overlay();
        let updated_win = self.resolve_window(window_id)?;
        Ok((cursor, updated_win))
    }

    /// Revokes a GM window assignment and releases locks & held inputs (Phase 3).
    pub fn unassign_window(&self, agent_id: &str, window_id: WindowId) -> Result<(), CoreError> {
        let releases = self
            .state
            .lock()
            .unwrap()
            .unassign_window(agent_id, window_id)?;
        let _ = self.kernel_gate.check_step(&KernelRequest::UnassignWindow {
            agent_id: agent_id.to_string(),
            window_id: window_id.canonical(),
        });
        self.backend.release_held_inputs(&releases);
        self.sync_overlay();
        Ok(())
    }

    /// Atomically hands off window ownership, exclusive lock, and cursor/task context
    /// from `from_agent_id` to `to_agent_id` gated by the Lean 4 kernel (Phase 3).
    #[allow(clippy::too_many_arguments)]
    pub fn handoff_window(
        &self,
        from_agent_id: &str,
        to_agent_id: &str,
        window_id: WindowId,
        to_task_id: Option<String>,
        to_character: Option<CharacterProfile>,
        to_color: Option<CursorColor>,
        note: Option<String>,
    ) -> Result<HandoffOutcome, CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.ensure_agent_registered_in_kernel(to_agent_id, None)?;

        self.gate_step(
            "handoff_window",
            KernelRequest::HandoffWindow {
                from_agent_id: from_agent_id.to_string(),
                to_agent_id: to_agent_id.to_string(),
                window_id: window_id.canonical(),
            },
        )?;

        let (outcome, releases, entry) = {
            let mut st = self.state.lock().unwrap();
            let (out, rels) = st.handoff_window(
                from_agent_id,
                to_agent_id,
                &live,
                to_task_id.clone(),
                to_character,
                to_color,
                note.clone(),
            )?;
            let audit_action = InputAction::Move { x: 0, y: 0 };
            let entry = st.record_audit(
                to_agent_id,
                to_task_id,
                Some(window_id),
                &audit_action,
                None,
                VerificationStatus::Verified {
                    evidence: format!(
                        "atomic_handoff:{from_agent_id}->{to_agent_id} (kernel={:?})",
                        self.kernel_gate.mode()
                    ),
                },
                0.0,
                false,
                None,
            );
            (out, rels, entry)
        };

        self.backend.release_held_inputs(&releases);
        self.write_audit_jsonl(&entry);
        self.sync_overlay();
        Ok(outcome)
    }

    /// Updates GUI task progress (`0..=100`), `task_id`, and `activity_label` on a cursor (Phase 3).
    pub fn update_task_progress(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        task_id: Option<String>,
        progress: Option<u8>,
        activity_label: Option<String>,
    ) -> Result<VirtualCursor, CoreError> {
        let cur = self.state.lock().unwrap().update_task_progress(
            agent_id,
            cursor_id,
            task_id,
            progress,
            activity_label,
        )?;
        self.sync_overlay();
        Ok(cur)
    }

    /// Discovers owned dialogs/popups for `parent_window_id` and evaluates inheritance eligibility (FR-015).
    pub fn list_dialogs(&self, parent_window_id: WindowId) -> Result<Vec<DialogInfo>, CoreError> {
        let parent = self.resolve_window(parent_window_id)?;
        let policy = self.state.lock().unwrap().dialog_policy();
        Ok(self.backend.discover_owned_dialogs(&parent, policy))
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
        let _ = self.kernel_gate.check_step(&KernelRequest::AssignWindow {
            agent_id: agent_id.to_string(),
            window_id: dialog_window_id.canonical(),
        });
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
        for tr in &transitions {
            match tr {
                PreemptionTransition::PausedByHuman { agent_id, .. } => {
                    let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
                        agent_id: agent_id.clone(),
                        to_status: KernelAgentStatus::PausedByHuman,
                    });
                }
                PreemptionTransition::AutoResumed { agent_id, .. } => {
                    let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
                        agent_id: agent_id.clone(),
                        to_status: KernelAgentStatus::Idle,
                    });
                }
                PreemptionTransition::AbortedByHuman { agent_id, .. } => {
                    let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
                        agent_id: agent_id.clone(),
                        to_status: KernelAgentStatus::Stopped,
                    });
                }
            }
        }
        if !transitions.is_empty() {
            self.sync_overlay();
        }
        transitions
    }

    /// Cleans up all locks, owned windows, cursors, and held inputs for an agent (FR-019).
    pub fn cleanup_agent(&self, agent_id: &str, reason: &str) -> usize {
        let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseAgent {
            agent_id: agent_id.to_string(),
        });
        let releases = self.state.lock().unwrap().cleanup_agent(agent_id, reason);
        let count = releases.len();
        self.backend.release_held_inputs(&releases);
        self.sync_overlay();
        count
    }

    /// Cleans up all locks, ownership, capture sessions, and held inputs when a target window closes (FR-019).
    pub fn cleanup_closed_window(&self, window_id: WindowId) -> usize {
        self.backend.invalidate_capture_session(window_id);
        let owner = self
            .state
            .lock()
            .unwrap()
            .owner_of(window_id)
            .map(str::to_string);
        if let Some(agent_id) = owner {
            let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
                agent_id,
                resource: KernelResource::Window {
                    window_id: window_id.canonical(),
                },
            });
        }
        let releases = self
            .state
            .lock()
            .unwrap()
            .cleanup_closed_window(window_id);
        let count = releases.len();
        self.backend.release_held_inputs(&releases);
        self.sync_overlay();
        count
    }

    /// Captures a screenshot via CDP (when matched) or the platform backend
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

        let mut res = if let Some(ref win) = live {
            let can_use_cdp = matches!(target, CaptureTarget::Window | CaptureTarget::Client)
                && options.crop_rect.is_none()
                && !options.include_diff_overlay
                && !options.grid
                && !options.force_print_window
                && self.cdp_backend.match_endpoint(win).is_some();
            if can_use_cdp {
                self.cdp_backend
                    .capture_screenshot(win, options.format, options.quality)
                    .unwrap_or_else(|_| self.backend.capture(Some(win), &target, &options))
            } else {
                self.backend.capture(Some(win), &target, &options)
            }
        } else {
            self.backend.capture(None, &target, &options)
        };
        if matches!(res.status, CaptureStatus::Captured { .. }) {
            if let Some(meta) = res.meta.take() {
                let registered = self.state.lock().unwrap().register_snapshot(meta);
                res.meta = Some(registered);
            }
        }
        Ok(res)
    }

    /// Extracts a structured UI tree via CDP (when matched) or the platform backend (FR-011).
    /// Always marked `untrusted_external_data = true` (FR-026).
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
        if self.cdp_backend.match_endpoint(&live).is_some() {
            if let Ok(tree) = self.cdp_backend.get_ui_tree(&live, max_depth, max_nodes) {
                return Ok(tree);
            }
        }
        self.backend.get_ui_tree(&live, max_depth, max_nodes)
    }

    /// Resolves a coordinate in any `CoordinateSpace` into `(client_pt, desktop_pt)`.
    pub fn resolve_point(
        &self,
        live: &WindowInfo,
        pt: PointF64,
        space: CoordinateSpace,
        snapshot_id: Option<&str>,
    ) -> Result<(PointI32, PointI32), CoreError> {
        let mon_rect = self.backend.monitor_for_window(live).map(|m| m.rect);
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

    /// Smoothly slides a virtual cursor from its current position to `target_client` over `duration_ms`
    /// using ~16ms cubic-smoothstep steps, aborting immediately on emergency stop or human pause.
    pub fn smooth_slide_cursor(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        target_client: PointI32,
        duration_ms: u64,
    ) -> Result<(), CoreError> {
        let dur_ms = duration_ms.min(3_000);
        if dur_ms == 0 {
            return Ok(());
        }
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;

        let start_desktop = {
            let mut st = self.state.lock().unwrap();
            st.authorize_action(
                agent_id,
                cursor_id,
                &live,
                &InputAction::Move {
                    x: target_client.x,
                    y: target_client.y,
                },
                None,
            )?;
            st.get_cursor(cursor_id)
                .map(|c| c.position)
                .unwrap_or_else(|| {
                    PointI32::new(
                        live.client_rect.left + live.client_rect.width() / 2,
                        live.client_rect.top + live.client_rect.height() / 2,
                    )
                })
        };

        let target_desktop = PointI32::new(
            live.client_rect.left + target_client.x,
            live.client_rect.top + target_client.y,
        );
        let steps = ((dur_ms as f64) / 16.0).ceil().clamp(1.0, 188.0) as u32;
        let step_sleep = Duration::from_millis((dur_ms / u64::from(steps)).max(1));

        for s in 1..=steps {
            self.check_emergency_atomic()?;
            {
                let mut st = self.state.lock().unwrap();
                st.check_agent_not_paused_or_stopped(agent_id)?;
                let raw_t = f64::from(s) / f64::from(steps);
                let ease = raw_t * raw_t * (3.0 - 2.0 * raw_t);
                let x = f64::from(start_desktop.x)
                    + f64::from(target_desktop.x - start_desktop.x) * ease;
                let y = f64::from(start_desktop.y)
                    + f64::from(target_desktop.y - start_desktop.y) * ease;
                st.set_cursor_slide_position(
                    cursor_id,
                    PointI32::new(x.round() as i32, y.round() as i32),
                );
            }
            self.sync_overlay();
            if s < steps {
                thread::sleep(step_sleep);
            }
        }
        Ok(())
    }

    /// Waits for `duration`, checking the atomic emergency-stop flag every ~20ms for immediate abort.
    pub fn wait_interruptible(&self, duration: Duration) -> Result<(), CoreError> {
        let deadline = Instant::now() + duration;
        loop {
            self.check_emergency_atomic()?;
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    /// Authorizes via Lean 4 kernel + EngineState, executes, optionally verifies before/after UI+pixel state,
    /// updates cursor/overlay, and audits an action.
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
                self.cleanup_closed_window(window_id);
                return Err(CoreError::WindowNotFound { window_id });
            }
            Err(e) => return Err(e),
        };

        // 1. Central EngineState authorization + stale snapshot validation.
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
            let tid = st.get_cursor(cursor_id).and_then(|c| c.task_id.clone());
            (st.mode(), tid)
        };

        // 2. Formal Lean 4 kernel gate BEFORE touching any OS backend (FR-020).
        let requires_physical_input = action.required_op() == AllowedOp::PhysicalInput;
        if let Err(err) = self.gate_step(
            action.name(),
            KernelRequest::ExecuteAction {
                agent_id: agent_id.to_string(),
                window_id: window_id.canonical(),
                requires_physical_input,
            },
        ) {
            let entry = self.state.lock().unwrap().record_audit(
                agent_id,
                task_id,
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
            self.write_audit_jsonl(&entry);
            return Err(err);
        }

        self.state
            .lock()
            .unwrap()
            .emit_event(EngineEvent::ActionStarted {
                agent_id: agent_id.to_string(),
                cursor_id: cursor_id.to_string(),
                window_id,
                action: action.name().to_string(),
            });

        // Detect password controls before logging sensitive text/values (FR-029/030).
        let is_password = match &action {
            InputAction::TypeText { sensitive, .. } => {
                *sensitive || self.backend.window_has_password_edit(&live)
            }
            InputAction::InvokeElement {
                element_id,
                element_action: crunch_mouse_core::ElementAction::SetValue { .. },
            } => self.backend.is_password_element(&live, element_id),
            _ => false,
        };

        let roi = action_client_roi(&action, &live);
        let (before_ui, before_rgba) = if verify_outcome {
            (
                self.backend.compute_ui_tree_digest(&live),
                self.backend.capture_raw_rgba(&live, roi),
            )
        } else {
            (None, None)
        };
        let before_pix = before_rgba.as_ref().map(|(_, _, data)| fnv1a_64(data));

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

        if verify_outcome
            && outcome.dispatched
            && !matches!(outcome.verification, VerificationStatus::Verified { .. })
        {
            thread::sleep(Duration::from_millis(25));
            let after_ui = self.backend.compute_ui_tree_digest(&live);
            let after_rgba = self.backend.capture_raw_rgba(&live, roi);
            let after_pix = after_rgba.as_ref().map(|(_, _, data)| fnv1a_64(data));

            let computed_diff = match (&before_rgba, &after_rgba) {
                (Some((w1, h1, b)), Some((w2, h2, a))) if w1 == w2 && h1 == h2 => {
                    compute_image_diff(b, a, *w1, *h1)
                }
                _ => None,
            };
            outcome.diff = computed_diff.clone();

            if before_ui.is_some() && after_ui.is_some() && before_ui != after_ui {
                outcome.verification = VerificationStatus::Verified {
                    evidence: "uia_tree_digest_changed".into(),
                };
            } else if let Some(ref d) = computed_diff {
                if d.meaningful_change {
                    outcome.verification = VerificationStatus::Verified {
                        evidence: format!(
                            "image_diff_changed(ratio={:.4},ssim={:.4},regions={})",
                            d.diff_ratio,
                            d.ssim,
                            d.changed_regions.len()
                        ),
                    };
                } else {
                    outcome.verification = VerificationStatus::Unverified {
                        reason: format!(
                            "dispatched cleanly; image diff below threshold (ratio={:.4}, ssim={:.4})",
                            d.diff_ratio, d.ssim
                        ),
                    };
                }
            } else if before_pix.is_some() && after_pix.is_some() && before_pix != after_pix {
                outcome.verification = VerificationStatus::Verified {
                    evidence: "pixel_roi_digest_changed".into(),
                };
            } else {
                outcome.verification = VerificationStatus::Unverified {
                    reason: "dispatched cleanly; no observable UI or pixel-ROI delta detected"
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

    /// Replays a recorded JSONL audit log (FR-030 / Phase 4).
    pub fn replay_audit_log(
        &self,
        path: &Path,
        mode: ReplayMode,
        speed_scale: f64,
    ) -> Result<ReplaySummary, CoreError> {
        let file = File::open(path).map_err(|e| CoreError::IoError {
            reason: format!("open audit log '{}': {e}", path.display()),
        })?;
        let mut entries = Vec::new();
        for (idx, line_res) in BufReader::new(file).lines().enumerate() {
            let line = line_res.map_err(|e| CoreError::IoError {
                reason: format!("read audit log line {}: {e}", idx + 1),
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: AuditEntry =
                serde_json::from_str(trimmed).map_err(|e| CoreError::IoError {
                    reason: format!("parse audit log line {}: {e}", idx + 1),
                })?;
            entries.push(entry);
        }

        let speed = if speed_scale.is_finite() && speed_scale > 0.0 {
            speed_scale
        } else {
            1.0
        };
        let mut steps = Vec::with_capacity(entries.len());
        let mut replayed = 0usize;
        let mut skipped_redacted = 0usize;
        let mut rejected = 0usize;
        let mut failed = 0usize;

        match mode {
            ReplayMode::Visual => {
                let mut visual_cursors: HashMap<String, VirtualCursor> = HashMap::new();
                let mut color_idx = 0usize;
                let step_delay = Duration::from_millis(((40.0 / speed).clamp(1.0, 150.0)) as u64);

                for entry in &entries {
                    let cur = visual_cursors
                        .entry(entry.agent_id.clone())
                        .or_insert_with(|| {
                            let c = VirtualCursor::new(
                                &entry.agent_id,
                                format!("replay-{}", entry.agent_id),
                                CursorColor::for_index(color_idx),
                            );
                            color_idx += 1;
                            c
                        });
                    cur.status = CursorStatus::Working;
                    cur.visible = true;

                    if is_entry_redacted(entry) {
                        cur.activity_label = format!("replay:{} [REDACTED]", entry.action);
                        skipped_redacted += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::SkippedRedacted,
                            reason: Some("redacted secret entry shown without payload".into()),
                        });
                    } else {
                        cur.activity_label = format!("replay:{}", entry.action);
                        if let Some(ref payload) = entry.action_payload {
                            let origin = entry
                                .target_window
                                .and_then(|wid| self.resolve_window(wid).ok())
                                .map(|w| (w.client_rect.left, w.client_rect.top))
                                .unwrap_or((120, 120));
                            let now = EngineState::now_ms();
                            match payload {
                                InputAction::Move { x, y }
                                | InputAction::MouseDown { x, y, .. }
                                | InputAction::MouseUp { x, y, .. }
                                | InputAction::Scroll { x, y, .. } => {
                                    cur.position = PointI32::new(origin.0 + *x, origin.1 + *y);
                                }
                                InputAction::Click { x, y, .. }
                                | InputAction::DoubleClick { x, y, .. } => {
                                    cur.position = PointI32::new(origin.0 + *x, origin.1 + *y);
                                    cur.last_click_ms = Some(now);
                                    cur.last_click_pos = Some(cur.position);
                                }
                                InputAction::Drag { to_x, to_y, .. } => {
                                    cur.position = PointI32::new(origin.0 + *to_x, origin.1 + *to_y);
                                    cur.last_click_ms = Some(now);
                                    cur.last_click_pos = Some(cur.position);
                                }
                                _ => {}
                            }
                        }
                        replayed += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::ReplayedVisual,
                            reason: None,
                        });
                    }

                    if let Some(ref ov) = self.overlay {
                        ov.sync_cursors(visual_cursors.values().cloned().collect());
                        thread::sleep(step_delay);
                    }
                }
                self.sync_overlay();
            }
            ReplayMode::Execute => {
                self.check_emergency_atomic()?;
                for entry in &entries {
                    if is_entry_redacted(entry) {
                        skipped_redacted += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::SkippedRedacted,
                            reason: Some("redacted secret entry is never re-executed".into()),
                        });
                        continue;
                    }
                    let Some(payload) = entry.action_payload.clone() else {
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::SkippedNoPayload,
                            reason: Some("audit entry has no replayable action_payload".into()),
                        });
                        continue;
                    };
                    let Some(wid) = entry.target_window else {
                        rejected += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::RejectedStale,
                            reason: Some("missing target_window in audit entry".into()),
                        });
                        continue;
                    };
                    if self.resolve_window(wid).is_err() {
                        rejected += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::RejectedStale,
                            reason: Some(format!(
                                "target window {} no longer exists or handle was reused",
                                wid.canonical()
                            )),
                        });
                        continue;
                    }
                    let cursor_id = {
                        let st = self.state.lock().unwrap();
                        st.cursors()
                            .into_iter()
                            .find(|c| c.agent_id == entry.agent_id)
                            .map(|c| c.cursor_id)
                    };
                    let Some(cursor_id) = cursor_id else {
                        rejected += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::RejectedUnauthorized,
                            reason: Some(format!(
                                "no live cursor authorized for agent '{}'",
                                entry.agent_id
                            )),
                        });
                        continue;
                    };

                    let label = format!("replay:{}", entry.action);
                    match self.execute_action_with_label(
                        &entry.agent_id,
                        &cursor_id,
                        wid,
                        payload,
                        None,
                        true,
                        Some(&label),
                    ) {
                        Ok(_) => {
                            replayed += 1;
                            steps.push(ReplayStepResult {
                                seq: entry.seq,
                                agent_id: entry.agent_id.clone(),
                                action: entry.action.clone(),
                                status: ReplayStepStatus::ReplayedExecuted,
                                reason: None,
                            });
                        }
                        Err(err) => {
                            let status = match err {
                                CoreError::WindowNotFound { .. }
                                | CoreError::StaleSnapshot { .. } => {
                                    rejected += 1;
                                    ReplayStepStatus::RejectedStale
                                }
                                CoreError::PermissionDenied { .. }
                                | CoreError::KernelRejected { .. }
                                | CoreError::ModeViolation { .. }
                                | CoreError::WindowNotAcquired { .. }
                                | CoreError::WindowAlreadyOwned { .. }
                                | CoreError::PausedByHuman { .. }
                                | CoreError::AgentNotActive { .. }
                                | CoreError::EmergencyStopActive { .. } => {
                                    rejected += 1;
                                    ReplayStepStatus::RejectedUnauthorized
                                }
                                _ => {
                                    failed += 1;
                                    ReplayStepStatus::Failed
                                }
                            };
                            steps.push(ReplayStepResult {
                                seq: entry.seq,
                                agent_id: entry.agent_id.clone(),
                                action: entry.action.clone(),
                                status,
                                reason: Some(err.to_string()),
                            });
                        }
                    }
                }
            }
        }

        Ok(ReplaySummary {
            mode,
            total_entries: entries.len(),
            replayed,
            skipped_redacted,
            rejected,
            failed,
            steps,
        })
    }

    pub fn pause(&self, agent_id: &str) {
        let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: agent_id.to_string(),
            to_status: KernelAgentStatus::Paused,
        });
        self.state.lock().unwrap().pause_agent(agent_id);
        self.sync_overlay();
    }

    pub fn resume(&self, agent_id: &str) -> Result<(), CoreError> {
        self.check_emergency_atomic()?;
        let _ = self.kernel_gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: agent_id.to_string(),
            to_status: KernelAgentStatus::Idle,
        });
        self.state.lock().unwrap().resume_agent(agent_id)?;
        self.sync_overlay();
        Ok(())
    }

    /// Triggers global emergency stop immediately (FR-027).
    pub fn emergency_stop(&self, reason: &str) -> usize {
        self.emergency_flag.store(true, Ordering::SeqCst);
        let _ = self.kernel_gate.check_step(&KernelRequest::EmergencyStop {
            reason: reason.to_string(),
        });
        let releases = self.state.lock().unwrap().trigger_emergency_stop(reason);
        let count = releases.len();
        self.backend.release_held_inputs(&releases);
        self.sync_overlay();
        count
    }

    pub fn reset_emergency_stop(&self) {
        self.emergency_flag.store(false, Ordering::SeqCst);
        let _ = self
            .kernel_gate
            .check_step(&KernelRequest::ResetEmergencyStop);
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
        _ => None,
    }
}
