use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    is_entry_redacted, AcquiredWindowTarget, AdapterInfo, AdapterRegistry, AgentPermissions,
    AllowedOp, AppAdapter, AppAdapterBackend, AuditEntry, BackendCapabilities, BackendSelector,
    CaptureResult, CaptureStatus, CaptureTarget, CharacterProfile, CoordinateContext,
    CoordinateSpace, CoreError, CursorColor, CursorStatus, DialogInfo, DialogInheritancePolicy,
    EngineEvent, EngineSnapshot, EngineState, EventRecord, ExecutionOutcome, HandoffOutcome,
    HumanActivitySample, InputAction, InputBackend, KernelAgentStatus, KernelDecision, KernelGate,
    KernelMode, KernelRequest, KernelResource, KernelStatus, LockGrant, LockMode, LockWaitPolicy,
    OperationMode, PointF64, PointI32, PreemptionTransition, RectI32, ReplayMode, ReplayStepResult,
    ReplayStepStatus, ReplaySummary, ResourceKind, ResumePolicy, RustMirrorGate, UiTreeSnapshot,
    VerificationStatus, VirtualCursor, WindowId, WindowInfo,
};

use crate::app_adapter::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
use crate::cdp::{CdpBackend, CdpEndpointConfig};
use crate::held::{HeldRoutes, Route};
use crate::image_ops::CaptureOptions;
use crate::lean_kernel::build_kernel_gate;
use crate::order::Order;
use crate::platform::{
    HotkeyConfig, HotkeyHost, OverlayHost, OverlayStats, PlatformBackend, PlatformCapabilities,
};
use crate::verify::{tree_identity, unique_element, BeforeAction, TreeStamp};
use crate::{ActionExpectation, ActionOptions, DeliveryOptions, FrameRequest, FrameTransfer};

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

struct SnapshotScope {
    background_confirmed: bool,
    agent: String,
    cursor: Option<String>,
    window: WindowId,
    cdp: bool,
    adapter: Option<Weak<dyn AppAdapter>>,
    generation: (u64, u64),
    title_hash: u64,
}

fn same_adapter(
    previous: &Option<Weak<dyn AppAdapter>>,
    current: &Option<Arc<dyn AppAdapter>>,
) -> bool {
    match (previous, current) {
        (None, None) => true,
        (Some(old), Some(new)) => old.ptr_eq(&Arc::downgrade(new)),
        _ => false,
    }
}

fn title_hash(title: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    title.hash(&mut hash);
    hash.finish()
}

/// Sequence numbers close the gap between checking a predicate and sleeping.
#[derive(Default)]
struct StateSignal {
    sequence: Mutex<u64>,
    changed: Condvar,
}

impl StateSignal {
    fn sequence(&self) -> u64 {
        *self.sequence.lock().unwrap()
    }

    fn notify(&self) {
        let mut n = self.sequence.lock().unwrap();
        *n = n.wrapping_add(1);
        self.changed.notify_all();
    }

    fn wait(&self, observed: u64, timeout: Duration) {
        let n = self.sequence.lock().unwrap();
        drop(
            self.changed
                .wait_timeout_while(n, timeout, |v| *v == observed)
                .unwrap(),
        );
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
        held: Arc<HeldRoutes<B>>,
        signal: Arc<StateSignal>,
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
                        let ids: Vec<_> = acquired.iter().map(|(_, id)| *id).collect();
                        let (sample, resolved) = backend.poll_human_targets(&ids);
                        let mut live_targets = Vec::with_capacity(acquired.len());
                        let mut closed_windows: Vec<(String, WindowId)> = Vec::new();

                        for ((agent_id, wid), window) in acquired.into_iter().zip(resolved) {
                            if let Some(info) = window.filter(|w| w.window_id == wid) {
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
                        let mut releases = Vec::new();
                        if let Ok(mut st) = state.lock() {
                            closed_windows
                                .retain(|(owner, wid)| st.owner_of(*wid) == Some(owner.as_str()));
                            live_targets.retain(|(owner, t)| {
                                st.owner_of(t.window_id) == Some(owner.as_str())
                            });
                            for &(_, wid) in &closed_windows {
                                releases.extend(st.cleanup_closed_window(wid));
                            }
                            transitions = st.process_human_sample(sample, &live_targets);
                            releases.extend(take_interrupted_inputs(&mut st, &transitions));
                        }
                        if !transitions.is_empty() || !closed_windows.is_empty() {
                            signal.notify();
                            held.release(&releases);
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

    /// Does not register shortcuts, start the runtime, enumerate windows, or capture frames.
    pub fn diagnose_environment() -> crate::EnvironmentReport {
        B::from_runtime_config(&RuntimeConfig::default()).environment_report()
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
    held: Arc<HeldRoutes<B>>,
    signal: Arc<StateSignal>,
    stop_serial: Arc<Mutex<()>>,
    emergency_flag: Arc<AtomicBool>,
    kernel_gate: Arc<dyn KernelGate>,
    kernel_registered_agents: Mutex<HashSet<String>>,
    request_order: Order,
    operation_order: Order,
    tree_stamps: Mutex<(u64, HashMap<String, TreeStamp>)>,
    snapshot_scopes: Mutex<HashMap<String, SnapshotScope>>,
    operation_ids: Mutex<HashMap<(String, String), Instant>>,
    adapter_registry: Arc<AdapterRegistry>,
    cdp_backend: CdpBackend,
    backends: Vec<Box<dyn InputBackend>>,
    overlay: Option<Arc<dyn OverlayHost>>,
    hotkey: Option<Box<dyn HotkeyHost>>,
    hotkey_started: bool,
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
        let held = Arc::new(HeldRoutes::new(Arc::clone(&backend), cdp_backend.clone()));
        let signal = Arc::new(StateSignal::default());
        let stop_serial = Arc::new(Mutex::new(()));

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
            let capture_cb = Arc::clone(&backend);
            let overlay_cb = overlay.as_ref().map(Arc::clone);
            let kernel_cb = Arc::clone(&kernel_gate);
            let held_cb = Arc::clone(&held);
            let signal_cb = Arc::clone(&signal);
            let serial_cb = Arc::clone(&stop_serial);
            let flag_cb = Arc::clone(&emergency_flag);
            backend.start_hotkey(
                config.hotkey,
                Arc::clone(&emergency_flag),
                Arc::new(move |reason| {
                    flag_cb.store(true, Ordering::SeqCst);
                    let _stop = serial_cb.lock().unwrap();
                    flag_cb.store(true, Ordering::SeqCst);
                    let releases = if let Ok(mut st) = state_cb.lock() {
                        st.trigger_emergency_stop(reason)
                    } else {
                        Vec::new()
                    };
                    signal_cb.notify();
                    capture_cb.stop_capture_streams(None);
                    held_cb.release(&releases);
                    let _ = kernel_cb.check_step(&KernelRequest::EmergencyStop {
                        reason: reason.to_string(),
                    });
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
            let cdp_hm = cdp_backend.clone();
            let backend_hm = Arc::clone(&backend);
            let overlay_hm = overlay.as_ref().map(Arc::clone);
            let kernel_hm = Arc::clone(&kernel_gate);
            let prev_paused: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
            Some(HumanMonitorWorker::start(
                Arc::clone(&backend),
                Arc::clone(&state),
                Arc::clone(&held),
                Arc::clone(&signal),
                Duration::from_millis(50),
                move |transitions, closed_windows| {
                    for (owner, wid) in closed_windows {
                        backend_hm.invalidate_capture_session(*wid);
                        cdp_hm.forget_window(*wid);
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
                                backend_hm.stop_capture_streams(Some(agent_id));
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
                                backend_hm.stop_capture_streams(Some(agent_id));
                                let _ = kernel_hm.check_step(&KernelRequest::TransitionAgent {
                                    agent_id: agent_id.clone(),
                                    to_status: KernelAgentStatus::Stopped,
                                });
                                synced_agents.insert(agent_id.clone());
                            }
                        }
                    }

                    if let Ok(snap) = state_hm.lock().map(|st| st.snapshot()) {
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
                                    && state_hm
                                        .lock()
                                        .is_ok_and(|st| st.is_agent_active_for_kernel(old_agent))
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
                            ov.sync_cursors(snap.cursors);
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
            held,
            signal,
            stop_serial,
            emergency_flag,
            kernel_gate,
            kernel_registered_agents: Mutex::new(HashSet::new()),
            request_order: Order::default(),
            operation_order: Order::default(),
            tree_stamps: Mutex::new((0, HashMap::new())),
            snapshot_scopes: Mutex::new(HashMap::new()),
            operation_ids: Mutex::new(HashMap::new()),
            adapter_registry,
            cdp_backend,
            backends,
            overlay,
            hotkey_started: hotkey.as_deref().is_some_and(HotkeyHost::is_registered),
            hotkey,
            _human_monitor: human_monitor,
            audit_file,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Keep multi-step requests (including preparation and post-click waits) ordered
    /// across concurrent transports. Individual runtime calls also use their own FIFO,
    /// so an embedding does not have to acquire this outer turn for single actions.
    pub fn begin_window_request(
        &self,
        window: WindowId,
        cursor: Option<&str>,
        active_agent: Option<(&str, (u64, u64))>,
    ) -> Result<impl Drop + '_, CoreError> {
        let Some((agent, generation)) = active_agent else {
            // Cleanup and release must also work during a pause or stop.
            return Ok(self.request_order.enter(window, cursor));
        };
        self.check_emergency_atomic()?;
        self.request_order.enter_checked(
            window,
            cursor,
            Some(&|| self.check_generation(agent, generation)),
        )
    }

    fn check_generation(&self, agent: &str, generation: (u64, u64)) -> Result<(), CoreError> {
        self.check_emergency_atomic()?;
        let st = self.state.lock().unwrap();
        if st.interruption_generation(agent) != generation {
            return Err(CoreError::TargetMismatch);
        }
        st.check_agent_not_paused_or_stopped(agent)
    }

    pub fn platform_name(&self) -> &'static str {
        self.backend.platform_name()
    }

    /// A queued action expires across a global stop or an interruption of this agent,
    /// even if the agent has already resumed before a worker becomes available.
    pub fn interruption_generation(&self, agent: &str) -> (u64, u64) {
        self.state.lock().unwrap().interruption_generation(agent)
    }

    /// One reservation covers preparation, dispatch, and verification. Do not store payloads
    /// or remove a reservation after an error. A missing receipt can mean the action ran.
    pub fn reserve_operation(&self, agent: &str, id: &str) -> Result<(), CoreError> {
        const RETENTION: Duration = Duration::from_secs(600);
        if agent.is_empty()
            || agent.len() > 256
            || id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
        {
            return Err(CoreError::InvalidCoordinate {
                reason:
                    "Invalid operation ID. No input sent. / 操作IDが無効なため入力しませんでした。"
                        .into(),
            });
        }
        let mut ids = self.operation_ids.lock().unwrap();
        let key = (agent.to_string(), id.to_string());
        if ids.get(&key).is_some_and(|at| at.elapsed() < RETENTION) {
            return Err(CoreError::PermissionDenied {
                agent_id: agent.into(), operation: "duplicate_operation".into(),
                reason: "Duplicate suppressed. Check the original result. / 重複要求は送信しませんでした。元の結果を確認してください。".into(),
            });
        }
        if ids.len() >= 4096 {
            ids.retain(|_, at| at.elapsed() < RETENTION);
            if ids.len() >= 4096 {
                return Err(CoreError::PermissionDenied {
                    agent_id: agent.into(), operation: "operation_capacity".into(),
                    reason: "Operation ID limit reached. No input sent. / 操作IDの上限に達したため入力しませんでした。".into(),
                });
            }
        }
        ids.insert(key, Instant::now());
        Ok(())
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

    pub fn register_process_cdp_endpoint(
        &self,
        cfg: CdpEndpointConfig,
        owner: crate::cdp::ListenerOwner,
    ) -> Result<CdpEndpointConfig, CoreError> {
        self.cdp_backend.register_process_endpoint(cfg, owner)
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

    pub fn environment_report(&self) -> crate::EnvironmentReport {
        let mut report = self.backend.environment_report();
        report.hotkey_registered = Some(self.is_hotkey_registered());
        report.human_monitor_running = Some(
            self._human_monitor
                .as_ref()
                .and_then(|worker| worker.handle.as_ref())
                .is_some_and(|h| !h.is_finished()),
        );
        report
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

    fn forget_target(&self, window: WindowId) {
        self.cdp_backend.forget_window(window);
        self.backend.invalidate_capture_session(window);
        self.expire_observations(window);
        self.signal.notify();
    }

    fn expire_observations(&self, window: WindowId) {
        self.snapshot_scopes
            .lock()
            .unwrap()
            .retain(|_, s| s.window != window);
        self.tree_stamps
            .lock()
            .unwrap()
            .1
            .retain(|_, s| s.window != window);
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
            if let Ok(cursors) = self.state.lock().map(|st| st.cursors()) {
                ov.sync_cursors(cursors);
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
        let owners: HashMap<_, _> = self
            .state
            .lock()
            .unwrap()
            .acquired_windows()
            .into_iter()
            .map(|(agent, id)| (id, agent))
            .collect();
        let exclude = self.exclude_window_ids();
        self.backend
            .list_windows(include_invisible, &exclude, &|wid| {
                owners.get(&wid).cloned()
            })
    }

    /// Resolves a `WindowId` verifying handle + PID + process creation time (FR-013).
    pub fn resolve_window(&self, window_id: WindowId) -> Result<WindowInfo, CoreError> {
        let owner = self
            .state
            .lock()
            .unwrap()
            .owner_of(window_id)
            .map(str::to_string);
        self.backend
            .resolve_window(window_id, &|_| owner.clone())
            .filter(|live| live.window_id == window_id)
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
        let strict = self
            .state
            .lock()
            .unwrap()
            .mode()
            .forbids_fallback_to_interfering();
        Ok(self
            .backends
            .iter()
            .map(|b| b.capabilities(&dummy_or_real))
            .map(|mut caps| {
                if strict {
                    let mut denial = None;
                    caps.supported_ops.retain(|op| {
                        if let Some(reason) = caps.kind.strict_input_denial(&dummy_or_real, *op) {
                            denial = Some(reason);
                            return false;
                        }
                        true
                    });
                    if let Some(reason) = denial {
                        caps.notes.push(reason.into());
                        caps.supports_unicode_text = false;
                    }
                }
                if self.backend.observation_only(dummy_or_real.window_id) {
                    caps.supported_ops.retain(|op| *op == AllowedOp::ReadUiTree);
                }
                caps
            })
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
        self.backend.stop_capture_streams(Some(&release.agent_id));
        self.held.release(&[release]);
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

    // A failed local grant must not release a pre-existing exclusive lock. If this was
    // an attempted upgrade, restore the previously accepted shared grant.
    fn restore_kernel_grant(&self, agent_id: &str, resource: KernelResource) {
        let prior = self.state.lock().unwrap().list_locks().into_iter()
            .find(|grant| grant.holder == agent_id && KernelResource::from(&grant.resource) == resource);
        if prior.as_ref().is_some_and(|grant| grant.mode == LockMode::ExclusiveWrite) {
            return;
        }
        let _ = self.kernel_gate.check_step(&KernelRequest::ReleaseResource {
            agent_id: agent_id.into(), resource: resource.clone(),
        });
        if let Some(grant) = prior {
            let _ = self.kernel_gate.check_step(&KernelRequest::AcquireResource {
                agent_id: agent_id.into(), resource, lock_mode: grant.mode,
            });
        }
    }

    /// Acquires a typed resource lock with `FailFast` or `WaitTimeout` + cycle detection (FR-016/017/020).
    pub fn acquire_resource(
        &self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
        wait_policy: LockWaitPolicy,
    ) -> Result<LockGrant, CoreError> {
        self.acquire_resource_if_current(
            agent_id,
            resource,
            lock_mode,
            wait_policy,
            self.interruption_generation(agent_id),
        )
    }

    pub fn acquire_resource_if_current(
        &self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
        wait_policy: LockWaitPolicy,
        generation: (u64, u64),
    ) -> Result<LockGrant, CoreError> {
        let validate = || self.check_generation(agent_id, generation);
        validate()?;
        self.ensure_agent_registered_in_kernel(agent_id, None)?;
        let deadline = match wait_policy {
            LockWaitPolicy::FailFast => None,
            LockWaitPolicy::WaitTimeout { timeout_ms } => Some(
                Instant::now()
                    .checked_add(Duration::from_millis(timeout_ms))
                    .ok_or(CoreError::InvalidCoordinate {
                        reason: "Invalid wait / 待機時間が無効です".into(),
                    })?,
            ),
        };

        let window = match &resource {
            ResourceKind::Window { window_id } => Some(*window_id),
            _ => None,
        };
        let result = (|| loop {
            let sequence = self.signal.sequence();
            let operation = match window {
                Some(id) => Some(
                    self.operation_order
                        .enter_checked(id, None, Some(&validate))?,
                ),
                None => {
                    validate()?;
                    None
                }
            };
            let k_res = KernelResource::from(&resource);
            let k_dec = self.kernel_gate.check_step(&KernelRequest::AcquireResource {
                agent_id: agent_id.to_string(),
                resource: k_res.clone(),
                lock_mode,
            })?;

            let accepted = matches!(k_dec, KernelDecision::Accept);
            let res = {
                let mut st = self.state.lock().unwrap();
                match k_dec {
                    KernelDecision::Accept
                        if st.interruption_generation(agent_id) != generation =>
                    {
                        Err(CoreError::TargetMismatch)
                    }
                    KernelDecision::Accept => {
                        st.acquire_resource(agent_id, resource.clone(), lock_mode)
                    }
                    KernelDecision::Reject { reason } => {
                        match st.check_resource(agent_id, &resource, lock_mode) {
                            Err(e) => Err(e),
                            Ok(_) => Err(CoreError::KernelRejected {
                                operation: "acquire_resource".into(),
                                reason,
                            }),
                        }
                    }
                }
            };

            if accepted && res.is_err() {
                self.restore_kernel_grant(agent_id, k_res.clone());
            }
            drop(operation);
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
                    let remaining = end.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    self.signal.wait(sequence, remaining);
                    if Instant::now() >= end {
                        return Err(err);
                    }
                }
                Err(other) => return Err(other),
            }
        })();
        if result.is_err() {
            self.state.lock().unwrap().clear_resource_wait(agent_id);
        }
        result
    }

    pub fn release_resource(&self, agent_id: &str, resource: &ResourceKind) -> bool {
        let _operation = match resource {
            ResourceKind::Window { window_id } => {
                Some(self.operation_order.enter(*window_id, None))
            }
            _ => None,
        };
        let _ = self
            .kernel_gate
            .check_step(&KernelRequest::ReleaseResource {
                agent_id: agent_id.to_string(),
                resource: KernelResource::from(resource),
            });
        let mut st = self.state.lock().unwrap();
        let owned = match resource {
            ResourceKind::Window { window_id } if st.owner_of(*window_id) == Some(agent_id) => {
                Some(*window_id)
            }
            _ => None,
        };
        if let Some(wid) = owned {
            let releases = st.take_held_inputs(agent_id, Some(wid));
            if st.release_window(agent_id, wid).is_err() {
                return false;
            }
            drop(st);
            self.held.release(&releases);
            self.forget_target(wid);
            self.sync_overlay();
            return true;
        }
        let released = st.release_resource(agent_id, resource);
        if released {
            self.signal.notify();
        }
        released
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
        self.acquire_window_if_current(
            agent_id,
            window_id,
            cursor_id,
            lock_process,
            self.interruption_generation(agent_id),
        )
    }

    pub fn acquire_window_if_current(
        &self,
        agent_id: &str,
        window_id: WindowId,
        cursor_id: Option<&str>,
        lock_process: bool,
        generation: (u64, u64),
    ) -> Result<WindowInfo, CoreError> {
        let _operation = self.operation_order.enter_checked(
            window_id,
            cursor_id,
            Some(&|| self.check_generation(agent_id, generation)),
        )?;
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
            let st = self.state.lock().unwrap();
            if let Some(owner) = st.owner_of(window_id).filter(|owner| *owner != agent_id) {
                return Err(CoreError::WindowAlreadyOwned {
                    window_id,
                    owner: owner.into(),
                });
            }
            st.check_resource(
                agent_id,
                &ResourceKind::Window { window_id },
                LockMode::ExclusiveWrite,
            )?;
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
                self.restore_kernel_grant(agent_id, win_kres);
                return Err(err);
            }
        }

        let local = {
            let mut st = self.state.lock().unwrap();
            if st.interruption_generation(agent_id) != generation {
                Err(CoreError::TargetMismatch)
            } else {
                st.acquire_window_opts(agent_id, &live, cursor_id, lock_process)
            }
        };
        if let Err(err) = local {
            if lock_process {
                self.restore_kernel_grant(agent_id, KernelResource::Process { pid: live.pid });
            }
            self.restore_kernel_grant(agent_id, win_kres);
            return Err(err);
        }

        self.sync_overlay();
        self.resolve_window(window_id)
    }

    pub fn release_window(&self, agent_id: &str, window_id: WindowId) -> Result<(), CoreError> {
        let _operation = self.operation_order.enter(window_id, None);
        let mut st = self.state.lock().unwrap();
        let releases = st.take_held_inputs(agent_id, Some(window_id));
        st.release_window(agent_id, window_id)?;
        drop(st);
        self.held.release(&releases);
        self.forget_target(window_id);
        let _ = self
            .kernel_gate
            .check_step(&KernelRequest::ReleaseResource {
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
        let _operation = self.operation_order.enter(window_id, None);
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        let already_owned = {
            let st = self.state.lock().unwrap();
            st.check_assignment_cursor(agent_id, &live, permissions.as_ref(), auto_create_cursor)?;
            st.check_resource(
                agent_id,
                &ResourceKind::Window { window_id },
                LockMode::ExclusiveWrite,
            )?;
            st.owner_of(window_id) == Some(agent_id)
        };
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

        let permissions_changed = permissions.is_some();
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
                if !already_owned {
                    let _ = self.kernel_gate.check_step(&KernelRequest::UnassignWindow {
                        agent_id: agent_id.to_string(),
                        window_id: window_id.canonical(),
                    });
                }
                return Err(err);
            }
        };

        if permissions_changed {
            self.backend.stop_capture_streams(Some(agent_id));
        }
        self.sync_overlay();
        let updated_win = self.resolve_window(window_id)?;
        Ok((cursor, updated_win))
    }

    /// Revokes a GM window assignment and releases locks & held inputs (Phase 3).
    pub fn unassign_window(&self, agent_id: &str, window_id: WindowId) -> Result<(), CoreError> {
        let _operation = self.operation_order.enter(window_id, None);
        let releases = self
            .state
            .lock()
            .unwrap()
            .unassign_window(agent_id, window_id)?;
        self.held.release(&releases);
        self.forget_target(window_id);
        let _ = self.kernel_gate.check_step(&KernelRequest::UnassignWindow {
            agent_id: agent_id.to_string(),
            window_id: window_id.canonical(),
        });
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
        let _operation = self.operation_order.enter(window_id, None);
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.ensure_agent_registered_in_kernel(to_agent_id, None)?;
        {
            let st = self.state.lock().unwrap();
            st.check_assignment_cursor(to_agent_id, &live, None, true)?;
        }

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

        self.held.release(&releases);
        self.forget_target(window_id);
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
        let _operation = self.operation_order.enter(dialog_window_id, cursor_id);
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
        dialog.validate_live_target(parent_window_id, &dialog_win)?;
        let already_owned = {
            let st = self.state.lock().unwrap();
            st.check_agent_not_paused_or_stopped(agent_id)?;
            if st.owner_of(parent_window_id) != Some(agent_id) {
                return Err(CoreError::WindowNotAcquired {
                    window_id: parent_window_id,
                    agent_id: agent_id.into(),
                });
            }
            crunch_mouse_core::validate_dialog_inheritance(
                st.dialog_policy(),
                parent_window_id,
                &dialog,
            )?;
            st.owner_of(dialog_window_id) == Some(agent_id)
        };
        self.gate_step(
            "inherit_dialog",
            KernelRequest::AssignWindow {
                agent_id: agent_id.to_string(),
                window_id: dialog_window_id.canonical(),
            },
        )?;
        let inherited = self.state.lock().unwrap().inherit_dialog(
            agent_id,
            parent_window_id,
            &dialog,
            &dialog_win,
            cursor_id,
        );
        if let Err(err) = inherited {
            if !already_owned {
                let _ = self.kernel_gate.check_step(&KernelRequest::UnassignWindow {
                    agent_id: agent_id.into(),
                    window_id: dialog_window_id.canonical(),
                });
            }
            return Err(err);
        }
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
        let mut st = self.state.lock().unwrap();
        let transitions = st.process_human_sample(sample, &live_targets);
        let releases = take_interrupted_inputs(&mut st, &transitions);
        drop(st);
        if !transitions.is_empty() {
            self.signal.notify();
        }
        self.held.release(&releases);
        for tr in &transitions {
            match tr {
                PreemptionTransition::PausedByHuman { agent_id, .. } => {
                    self.backend.stop_capture_streams(Some(agent_id));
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
                    self.backend.stop_capture_streams(Some(agent_id));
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
        let mut st = self.state.lock().unwrap();
        let owned = st.acquired_windows();
        let releases = st.cleanup_agent(agent_id, reason);
        drop(st);
        self.signal.notify();
        self.backend.stop_capture_streams(Some(agent_id));
        self.held.release(&releases);
        self.kernel_registered_agents
            .lock()
            .unwrap()
            .remove(agent_id);
        for (owner, wid) in owned {
            if owner == agent_id {
                self.forget_target(wid);
            }
        }
        let count = releases.len();
        self.sync_overlay();
        count
    }

    /// Cleans up all locks, ownership, capture sessions, and held inputs when a target window closes (FR-019).
    pub fn cleanup_closed_window(&self, window_id: WindowId) -> usize {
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
        self.held.release(&releases);
        self.forget_target(window_id);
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
        self.screenshot_with_delivery(
            agent_id,
            cursor_id,
            window_id,
            target,
            options,
            DeliveryOptions::default(),
        )
        .map(|(capture, _)| capture)
    }

    pub fn screenshot_with_delivery(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: Option<WindowId>,
        target: CaptureTarget,
        options: CaptureOptions,
        delivery: DeliveryOptions,
    ) -> Result<(CaptureResult, FrameTransfer), CoreError> {
        self.screenshot_if_current(
            agent_id,
            cursor_id,
            window_id,
            target,
            options,
            delivery,
            self.interruption_generation(agent_id),
        )
    }

    /// A deferred read must not start a new stream after its original lease expired.
    #[allow(clippy::too_many_arguments)]
    pub fn screenshot_if_current(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: Option<WindowId>,
        target: CaptureTarget,
        options: CaptureOptions,
        mut delivery: DeliveryOptions,
        generation: (u64, u64),
    ) -> Result<(CaptureResult, FrameTransfer), CoreError> {
        let validate = || self.check_observation_generation(agent_id, generation);
        let _operation = match window_id {
            Some(id) => Some(
                self.operation_order
                    .enter_checked(id, cursor_id, Some(&validate))?,
            ),
            None => {
                validate()?;
                None
            }
        };
        let is_desktop = matches!(
            target,
            CaptureTarget::Desktop | CaptureTarget::Monitor { .. }
        );
        let live = match window_id {
            Some(wid) => Some(self.resolve_window(wid)?),
            None => None,
        };
        let authorization = self.state.lock().unwrap().authorize_observation(
            agent_id,
            cursor_id,
            live.as_ref(),
            AllowedOp::Screenshot,
            is_desktop,
        );
        if is_desktop
            && cursor_id.is_none()
            && matches!(authorization, Err(CoreError::PermissionDenied { .. }))
        {
            return Ok((CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "An authorized cursor is required for desktop capture. / デスクトップ取得には許可されたカーソルが必要です。".into(),
            }), FrameTransfer::Unavailable));
        }
        authorization?;

        let recovery_window = {
            let st = self.state.lock().unwrap();
            if st.interruption_generation(agent_id) != generation {
                return Err(CoreError::TargetMismatch);
            }
            if delivery
                .since_snapshot_id
                .as_deref()
                .is_some_and(|id| st.get_snapshot(id).is_none())
            {
                delivery.since_snapshot_id = None;
            }
            window_id.filter(|id| st.needs_focus_check(*id) && st.owner_of(*id) == Some(agent_id))
        };
        let started_in_background = recovery_window.is_none_or(|id| {
            // Only the latest observation may authorize the next step.
            self.expire_observations(id);
            !is_desktop && self.backend.is_background_target(id)
        });
        let request = FrameRequest::new(agent_id, cursor_id, &target, generation, delivery);
        if window_id.is_some_and(|wid| self.backend.observation_only(wid)) {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.into(),
                operation: "screenshot".into(),
                reason: "Tree access only / 要素参照のみ許可されています".into(),
            });
        }
        let adapter = match &live {
            Some(w) if !is_desktop => self
                .adapter_registry
                .resolve(w)?
                .as_ref()
                .map(Arc::downgrade),
            _ => None,
        };
        let mut cdp = false;
        let mut res = if let Some(win) = live.as_ref() {
            if win.minimized && !is_desktop {
                return Ok((
                    CaptureResult::failed(CaptureStatus::Minimized),
                    FrameTransfer::Unavailable,
                ));
            }
            let can_use_cdp = matches!(
                target,
                CaptureTarget::Window | CaptureTarget::Client | CaptureTarget::SubRect { .. }
            ) && !options.force_print_window
                && self.cdp_backend.resolve_endpoint(win)?.is_some();
            if can_use_cdp {
                let result = self
                    .cdp_backend
                    .capture_for_delivery(win, &target, &options, &request)?;
                cdp = true;
                result
            } else if !is_desktop && win.owner_agent.as_deref() == Some(agent_id) {
                // A one-shot observation alone does not grant permission to keep streaming.
                let lease = || {
                    if self.emergency_flag.load(Ordering::SeqCst) {
                        return false;
                    }
                    let st = self.state.lock().unwrap();
                    st.owner_of(win.window_id) == Some(agent_id)
                        && st.interruption_generation(agent_id) == generation
                        && st.check_agent_not_paused_or_stopped(agent_id).is_ok()
                        && st
                            .authorize_observation(
                                agent_id,
                                cursor_id,
                                Some(win),
                                AllowedOp::Screenshot,
                                false,
                            )
                            .is_ok()
                };
                self.backend
                    .capture_acquired_window(win, &target, &options, &request, &lease)
            } else {
                self.backend
                    .capture_for_delivery(Some(win), &target, &options, &request)
            }
        } else {
            self.backend
                .capture_for_delivery(None, &target, &options, &request)
        };
        validate()?;
        if let Some(win) = live.as_ref().filter(|_| !is_desktop) {
            if matches!(res.status, CaptureStatus::Captured { .. }) {
                let current = self.resolve_window(win.window_id)?;
                if current.title != win.title
                    || current.client_rect != win.client_rect
                    || current.window_rect != win.window_rect
                    || current.dpi != win.dpi
                    || current.minimized
                {
                    self.invalidate_capture_session(win.window_id);
                    return Err(CoreError::TargetMismatch);
                }
            }
        }
        if let Some(meta) = res.meta.take() {
            let background_confirmed = recovery_window.is_none_or(|id| {
                started_in_background && id == meta.window_id && self.backend.is_background_target(id)
            });
            let mut st = self.state.lock().unwrap();
            st.authorize_observation(
                agent_id,
                cursor_id,
                live.as_ref(),
                AllowedOp::Screenshot,
                is_desktop,
            )?;
            if st.interruption_generation(agent_id) != generation {
                return Err(CoreError::TargetMismatch);
            }
            let background_confirmed = background_confirmed
                && (!st.needs_focus_check(meta.window_id) || recovery_window == Some(meta.window_id));
            let registered = st.register_snapshot(meta);
            let mut scopes = self.snapshot_scopes.lock().unwrap();
            scopes.retain(|id, entry| {
                st.get_snapshot(id).is_some()
                    && !(entry.window == registered.window_id && entry.cdp && cdp)
            });
            scopes.insert(
                registered.snapshot_id.clone(),
                SnapshotScope {
                    background_confirmed,
                    agent: agent_id.into(),
                    cursor: cursor_id.map(str::to_owned),
                    window: registered.window_id,
                    cdp,
                    adapter,
                    generation,
                    title_hash: title_hash(live.as_ref().map_or("", |w| &w.title)),
                },
            );
            res.meta = Some(registered);
        }
        let transfer = request.complete(&mut res);
        Ok((res, transfer))
    }

    fn check_observation_generation(
        &self,
        agent: &str,
        generation: (u64, u64),
    ) -> Result<(), CoreError> {
        self.check_emergency_atomic()?;
        if self.interruption_generation(agent) != generation {
            return Err(CoreError::TargetMismatch);
        }
        Ok(())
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
        let generation = self.interruption_generation(agent_id);
        let _operation = self.operation_order.enter_checked(
            window_id,
            cursor_id,
            Some(&|| self.check_observation_generation(agent_id, generation)),
        )?;
        self.read_tree_with_window(
            agent_id, cursor_id, window_id, max_depth, max_nodes, generation,
        )
        .map(|(tree, _)| tree)
    }

    pub(crate) fn read_tree(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: WindowId,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        self.read_tree_with_window(
            agent_id,
            cursor_id,
            window_id,
            max_depth,
            max_nodes,
            self.interruption_generation(agent_id),
        )
        .map(|(tree, _)| tree)
    }

    fn read_tree_with_window(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        window_id: WindowId,
        max_depth: usize,
        max_nodes: usize,
        generation: (u64, u64),
    ) -> Result<(UiTreeSnapshot, WindowInfo), CoreError> {
        self.check_emergency_atomic()?;
        let live = self.resolve_window(window_id)?;
        self.check_observation_generation(agent_id, generation)?;
        self.state.lock().unwrap().authorize_observation(
            agent_id,
            cursor_id,
            Some(&live),
            AllowedOp::ReadUiTree,
            false,
        )?;
        let tree = if !self.backend.observation_only(window_id)
            && self.cdp_backend.resolve_endpoint(&live)?.is_some()
        {
            self.cdp_backend.get_ui_tree(&live, max_depth, max_nodes)?
        } else {
            self.backend.get_ui_tree(&live, max_depth, max_nodes)?
        };
        self.check_emergency_atomic()?;
        let st = self.state.lock().unwrap();
        if tree.window_id != window_id || st.interruption_generation(agent_id) != generation {
            return Err(CoreError::TargetMismatch);
        }
        st.authorize_observation(
            agent_id,
            cursor_id,
            Some(&live),
            AllowedOp::ReadUiTree,
            false,
        )?;
        Ok((tree, live))
    }

    /// Bind a short-lived, optional selection token to the inspected tree, not its values.
    pub fn inspect_tree(
        &self,
        agent: &str,
        cursor: Option<&str>,
        window: WindowId,
        depth: usize,
        limit: usize,
    ) -> Result<(UiTreeSnapshot, String), CoreError> {
        self.inspect_tree_if_current(
            agent,
            cursor,
            window,
            depth,
            limit,
            self.interruption_generation(agent),
        )
    }

    pub fn inspect_tree_if_current(
        &self,
        agent: &str,
        cursor: Option<&str>,
        window: WindowId,
        depth: usize,
        limit: usize,
        generation: (u64, u64),
    ) -> Result<(UiTreeSnapshot, String), CoreError> {
        let _operation = self.operation_order.enter_checked(
            window,
            cursor,
            Some(&|| self.check_observation_generation(agent, generation)),
        )?;
        let recovering = {
            let st = self.state.lock().unwrap();
            st.needs_focus_check(window) && st.owner_of(window) == Some(agent)
        };
        let started_in_background = !recovering || self.backend.is_background_target(window);
        let (tree, live) =
            self.read_tree_with_window(agent, cursor, window, depth, limit, generation)?;
        if recovering {
            self.expire_observations(window);
        }
        let stamp = TreeStamp {
            background_confirmed: !recovering
                || (started_in_background && self.backend.is_background_target(window)),
            agent: agent.into(),
            adapter: self
                .adapter_registry
                .resolve(&live)?
                .as_ref()
                .map(Arc::downgrade),
            title_hash: title_hash(&live.title),
            cursor: cursor.map(str::to_string),
            window,
            generation,
            depth,
            limit,
            identity: tree_identity(&tree),
            created: Instant::now(),
        };
        let mut stamps = self.tree_stamps.lock().unwrap();
        stamps.0 = stamps.0.wrapping_add(1);
        let id = format!("tree-{}", stamps.0);
        stamps
            .1
            .retain(|_, s| s.created.elapsed() < Duration::from_secs(60));
        if stamps.1.len() >= 64 {
            if let Some(old) = stamps
                .1
                .iter()
                .min_by_key(|(_, t)| t.created)
                .map(|(k, _)| k.clone())
            {
                stamps.1.remove(&old);
            }
        }
        stamps.1.insert(id.clone(), stamp);
        Ok((tree, id))
    }

    pub(crate) fn verification_pixels(
        &self,
        window: &WindowInfo,
        before: &BeforeAction,
    ) -> Option<(u32, u32, Vec<u8>)> {
        if before.cdp {
            self.cdp_backend.verification_pixels(window, before.roi)
        } else {
            self.backend.capture_raw_rgba(window, before.roi)
        }
    }

    /// Resolves a coordinate in any `CoordinateSpace` into `(client_pt, desktop_pt)`.
    pub fn resolve_point(
        &self,
        live: &WindowInfo,
        pt: PointF64,
        space: CoordinateSpace,
        snapshot_id: Option<&str>,
    ) -> Result<(PointI32, PointI32), CoreError> {
        let mon_rect = if space == CoordinateSpace::Monitor {
            Some(
                self.backend
                    .monitor_for_window(live)
                    .ok_or(CoreError::TargetMismatch)?
                    .rect,
            )
        } else {
            None
        };
        if !pt.x.is_finite() || !pt.y.is_finite() {
            return Err(CoreError::TargetMismatch);
        }
        let ctx = if let Some(sid) = snapshot_id {
            let st = self.state.lock().unwrap();
            let meta = st.validate_snapshot(sid, live, None)?;
            CoordinateContext::from_snapshot(meta, mon_rect)
        } else {
            CoordinateContext::from_window(live, mon_rect)
        };
        if space == CoordinateSpace::CaptureImage
            && (snapshot_id.is_none()
                || pt.x < 0.0
                || pt.y < 0.0
                || pt.x >= f64::from(ctx.image_size.width)
                || pt.y >= f64::from(ctx.image_size.height))
        {
            return Err(CoreError::TargetMismatch);
        }
        let mut desktop = ctx
            .transform(pt, space, CoordinateSpace::DesktopAbsolute)?
            .round_i32();
        if matches!(
            space,
            CoordinateSpace::Normalized | CoordinateSpace::CaptureImage
        ) {
            // Inclusive normalized endpoints and rounding of scaled images must stay in the crop.
            desktop.x = desktop.x.min(ctx.capture_rect.right.saturating_sub(1));
            desktop.y = desktop.y.min(ctx.capture_rect.bottom.saturating_sub(1));
            if !ctx.capture_rect.contains(desktop) {
                return Err(CoreError::TargetMismatch);
            }
        }
        let client = PointI32::new(
            desktop
                .x
                .checked_sub(live.client_rect.left)
                .ok_or(CoreError::TargetMismatch)?,
            desktop
                .y
                .checked_sub(live.client_rect.top)
                .ok_or(CoreError::TargetMismatch)?,
        );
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
        self.smooth_slide_cursor_if_current(
            agent_id,
            cursor_id,
            window_id,
            target_client,
            duration_ms,
            self.interruption_generation(agent_id),
        )
    }

    /// Keep the original admission across coordinate resolution and animation.
    pub fn smooth_slide_cursor_if_current(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        target_client: PointI32,
        duration_ms: u64,
        generation: (u64, u64),
    ) -> Result<(), CoreError> {
        let dur_ms = duration_ms.min(3_000);
        if dur_ms == 0 {
            return Ok(());
        }
        self.check_emergency_atomic()?;
        let _operation = self.operation_order.enter_checked(
            window_id,
            Some(cursor_id),
            Some(&|| self.check_generation(agent_id, generation)),
        )?;
        let live = self.resolve_window(window_id)?;

        if self.backend.observation_only(window_id) {
            return Err(CoreError::TargetMismatch);
        }
        let start_desktop = {
            let mut st = self.state.lock().unwrap();
            if st.interruption_generation(agent_id) != generation {
                return Err(CoreError::TargetMismatch);
            }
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

        self.gate_step(
            "move",
            KernelRequest::ExecuteAction {
                agent_id: agent_id.into(),
                window_id: window_id.canonical(),
                requires_physical_input: false,
            },
        )?;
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
                if st.interruption_generation(agent_id) != generation
                    || st.owner_of(window_id) != Some(agent_id)
                {
                    return Err(CoreError::TargetMismatch);
                }
                let raw_t = f64::from(s) / f64::from(steps);
                let ease = raw_t * raw_t * (3.0 - 2.0 * raw_t);
                let x = f64::from(start_desktop.x)
                    + (f64::from(target_desktop.x) - f64::from(start_desktop.x)) * ease;
                let y = f64::from(start_desktop.y)
                    + (f64::from(target_desktop.y) - f64::from(start_desktop.y)) * ease;
                st.set_cursor_slide_position(
                    cursor_id,
                    PointI32::new(x.round() as i32, y.round() as i32),
                );
            }
            self.sync_overlay();
            if s < steps {
                self.wait_for_agent_if_current(agent_id, step_sleep, generation)?;
            }
        }
        Ok(())
    }

    /// Wait until the deadline or a stop, including a stop immediately followed by a reset.
    pub fn wait_interruptible(&self, duration: Duration) -> Result<(), CoreError> {
        self.wait_for_agent("", duration)
    }

    pub fn wait_for_agent(&self, agent_id: &str, duration: Duration) -> Result<(), CoreError> {
        self.wait_for_agent_if_current(agent_id, duration, self.interruption_generation(agent_id))
    }

    pub fn wait_for_agent_if_current(
        &self,
        agent_id: &str,
        duration: Duration,
        generation: (u64, u64),
    ) -> Result<(), CoreError> {
        let start = Instant::now();
        loop {
            let sequence = self.signal.sequence();
            self.check_emergency_atomic()?;
            {
                let st = self.state.lock().unwrap();
                st.check_agent_not_paused_or_stopped(agent_id)?;
                if st.interruption_generation(agent_id) != generation {
                    return Err(CoreError::TargetMismatch);
                }
            }
            let remaining = duration.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok(());
            }
            self.signal
                .wait(sequence, remaining.min(Duration::from_secs(1)));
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
        self.execute_action_with_options(
            agent_id,
            cursor_id,
            window_id,
            action,
            snapshot_id,
            verify_outcome,
            activity_label,
            &ActionOptions::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_action_with_options(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        action: InputAction,
        snapshot_id: Option<&str>,
        verify_outcome: bool,
        activity_label: Option<&str>,
        options: &ActionOptions,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_action_if_current(
            agent_id,
            cursor_id,
            window_id,
            action,
            snapshot_id,
            verify_outcome,
            activity_label,
            options,
            self.interruption_generation(agent_id),
        )
    }

    /// A request that was interrupted during preparation must not become a new send
    /// when the next step starts after a resume.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_action_if_current(
        &self,
        agent_id: &str,
        cursor_id: &str,
        window_id: WindowId,
        action: InputAction,
        snapshot_id: Option<&str>,
        verify_outcome: bool,
        activity_label: Option<&str>,
        options: &ActionOptions,
        requested: (u64, u64),
    ) -> Result<ExecutionOutcome, CoreError> {
        self.check_emergency_atomic()?;
        let _operation = self.operation_order.enter_checked(
            window_id,
            Some(cursor_id),
            Some(&|| self.check_generation(agent_id, requested)),
        )?;
        let live = match self.resolve_window(window_id) {
            Ok(w) => w,
            Err(CoreError::WindowNotFound { .. }) => {
                self.cleanup_closed_window(window_id);
                return Err(CoreError::WindowNotFound { window_id });
            }
            Err(e) => return Err(e),
        };

        // 1. Central EngineState authorization + stale snapshot validation.
        if self.backend.observation_only(window_id) {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.into(),
                operation: action.name().into(),
                reason:
                    "Input disabled on this read-only target / 参照専用の対象に入力は行いません"
                        .into(),
            });
        }
        let (mode, task_id, generation, binding, recovering) = {
            let mut st = self.state.lock().unwrap();
            if st.interruption_generation(agent_id) != requested {
                return Err(CoreError::TargetMismatch);
            }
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
            let binding = st.get_cursor(cursor_id).and_then(|c| c.target_window);
            (
                st.mode(),
                tid,
                st.interruption_generation(agent_id),
                binding,
                st.needs_focus_check(window_id),
            )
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

        if let Some(condition) = &options.expect {
            condition.validate(&live)?;
            let op = if matches!(condition, ActionExpectation::RegionChanged { .. }) {
                AllowedOp::Screenshot
            } else {
                AllowedOp::ReadUiTree
            };
            self.state.lock().unwrap().authorize_observation(
                agent_id,
                Some(cursor_id),
                Some(&live),
                op,
                false,
            )?;
        }
        let adapter = self.adapter_registry.resolve(&live)?;
        let expected_adapter = adapter.as_ref().map(Arc::downgrade);
        let strict_chrome = mode.forbids_fallback_to_interfering()
            && live.app_name.eq_ignore_ascii_case("chrome.exe");
        const RECOVERY_REASON: &str = concat!(
            "No input sent. Observe only while focused. Use a fresh background snapshot_id ",
            "or tree_id for the next distinct step. Never resend. / 未送信。前面では結果確認のみ。",
            "背景に戻ってから新しいsnapshot_idまたはtree_idで次の別操作へ。前の操作は再送しないでください。"
        );
        let recovery_denied = || CoreError::PermissionDenied {
            agent_id: agent_id.into(),
            operation: "focus_recheck".into(),
            reason: RECOVERY_REASON.into(),
        };
        if recovering {
            if self._human_monitor.is_some() {
                self.inject_human_sample(self.backend.sample_human_activity());
            }
            self.check_generation(agent_id, generation)?;
            if snapshot_id.is_none() && options.tree_id.is_none() {
                return Err(recovery_denied());
            }
        }
        let check_foreground = || {
            if (recovering || strict_chrome) && !self.backend.is_background_target(window_id) {
                if recovering {
                    self.expire_observations(window_id);
                    return Err(recovery_denied());
                }
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.into(),
                    operation: action.name().into(),
                    reason: "Cannot exclude foreground or keyboard focus on Chrome. Input withheld. / Chromeが前面または入力先である可能性があるため入力を見送りました。".into(),
                });
            }
            Ok(())
        };
        check_foreground()?;
        if let Some(token) = &options.tree_id {
            let InputAction::InvokeElement { element_id, .. } = &action else {
                return Err(CoreError::TargetMismatch);
            };
            let stamp = self
                .tree_stamps
                .lock()
                .unwrap()
                .1
                .get(token)
                .cloned()
                .ok_or(CoreError::TargetMismatch)?;
            if recovering && !stamp.background_confirmed {
                return Err(recovery_denied());
            }
            if stamp.agent != agent_id
                || stamp.window != window_id
                || stamp.title_hash != title_hash(&live.title)
                || !same_adapter(&stamp.adapter, &adapter)
                || stamp.generation != generation
                || stamp.cursor.as_ref().is_some_and(|c| c != cursor_id)
                || stamp.created.elapsed() > Duration::from_secs(60)
            {
                return Err(CoreError::TargetMismatch);
            }
            let tree = self.read_tree(
                agent_id,
                Some(cursor_id),
                window_id,
                stamp.depth,
                stamp.limit,
            )?;
            if tree_identity(&tree) != stamp.identity
                || !unique_element(&tree.root, element_id).is_some_and(|n| n.enabled)
            {
                return Err(CoreError::TargetMismatch);
            }
        }
        let required = self
            .held
            .required_backend(cursor_id, &live, adapter.as_ref())?;
        let cdp = self.cdp_backend.resolve_endpoint(&live)?.is_some();
        let remote = adapter.is_some() || cdp;
        if let Some(id) = snapshot_id {
            let scopes = self.snapshot_scopes.lock().unwrap();
            if recovering && !scopes.get(id).is_some_and(|s| s.background_confirmed) {
                return Err(recovery_denied());
            }
            if !scopes.get(id).is_some_and(|s| {
                s.agent == agent_id
                    && s.window == window_id
                    && s.cursor.as_ref().is_none_or(|c| c == cursor_id)
                    && s.cdp == cdp
                    && (cdp || same_adapter(&s.adapter, &adapter))
                    && s.generation == generation
                    && s.title_hash == title_hash(&live.title)
            }) {
                return Err(CoreError::TargetMismatch);
            }
        }
        // A native password probe cannot establish that remote text is safe to log.
        let is_password = match &action {
            InputAction::TypeText { sensitive, .. } => {
                *sensitive || remote || self.backend.window_has_password_edit(&live)
            }
            InputAction::InvokeElement {
                element_id,
                element_action: crunch_mouse_core::ElementAction::SetValue { .. },
            } => remote || self.backend.is_password_element(&live, element_id),
            _ => false,
        };

        let can_observe = |op| {
            self.state
                .lock()
                .unwrap()
                .authorize_observation(agent_id, Some(cursor_id), Some(&live), op, false)
                .is_ok()
        };
        let mut before = BeforeAction {
            cdp,
            ..Default::default()
        };
        match options.expect.as_ref() {
            Some(ActionExpectation::RegionChanged { rect }) => {
                if is_password {
                    return Err(CoreError::PermissionDenied {
                        agent_id: agent_id.into(), operation: action.name().into(),
                        reason: "No image verification for sensitive input / 機密入力の画像確認は行いません".into(),
                    });
                }
                before.roi = Some(*rect);
                before.pixels = self.verification_pixels(&live, &before);
                if before.pixels.is_none() {
                    return Err(CoreError::TargetMismatch);
                }
            }
            None if verify_outcome => {
                before.roi = action_client_roi(&action, &live);
                if !strict_chrome && !cdp && can_observe(AllowedOp::ReadUiTree) {
                    before.digest = self.backend.compute_ui_tree_digest(&live);
                }
                if !is_password && can_observe(AllowedOp::Screenshot) {
                    before.pixels = self.verification_pixels(&live, &before);
                }
            }
            _ => {}
        }

        self.check_emergency_atomic()?;

        let check = || {
            self.check_emergency_atomic()?;
            check_foreground()?;
            if (self.hotkey_started && !self.is_hotkey_registered())
                || self
                    ._human_monitor
                    .as_ref()
                    .is_some_and(|worker| worker.handle.as_ref().is_none_or(|h| h.is_finished()))
            {
                self.emergency_stop(
                    "Safety listener stopped / 停止キーまたは人間優先の監視が停止しました",
                );
                return self.check_emergency_atomic();
            }
            if !same_adapter(&expected_adapter, &self.adapter_registry.resolve(&live)?) {
                return Err(CoreError::TargetMismatch);
            }
            let st = self.state.lock().unwrap();
            st.check_agent_not_paused_or_stopped(agent_id)?;
            if st.interruption_generation(agent_id) != generation
                || st.owner_of(window_id) != Some(agent_id)
                || !st.get_cursor(cursor_id).is_some_and(|c| {
                    c.agent_id == agent_id
                        && (c.target_window == binding || c.target_window == Some(window_id))
                })
            {
                return Err(CoreError::TargetMismatch);
            }
            Ok(())
        };
        // Native accessibility APIs can cause an application to activate itself.
        let observe_focus = recovering
            || live.available_backends.iter().any(|kind| {
                matches!(
                    kind,
                    crunch_mouse_core::BackendKind::MacAx
                        | crunch_mouse_core::BackendKind::AtSpi2
                        | crunch_mouse_core::BackendKind::Win32Message
                        | crunch_mouse_core::BackendKind::UiAutomation
                )
            });
        let previous_focus = if observe_focus {
            self.backend.side_effect_probe().foreground_window()
        } else {
            None
        };
        self.state
            .lock()
            .unwrap()
            .emit_event(EngineEvent::ActionStarted {
                agent_id: agent_id.to_string(),
                cursor_id: cursor_id.to_string(),
                window_id,
                action: action.name().to_string(),
            });

        let exec_res = (|| {
            let current = self.resolve_window(window_id)?;
            if live.client_rect != current.client_rect
                || live.window_rect != current.window_rect
                || live.dpi != current.dpi
                || live.app_name != current.app_name
                || live.class_name != current.class_name
                || live.title != current.title
                || current.minimized
            {
                return Err(CoreError::TargetMismatch);
            }
            if self.adapter_registry.resolve(&current)?.is_some() != adapter.is_some() {
                return Err(CoreError::TargetMismatch);
            }
            let endpoint = self.cdp_backend.resolve_endpoint(&current)?;
            if cdp != endpoint.is_some() {
                return Err(CoreError::TargetMismatch);
            }
            if let Some(sid) = snapshot_id {
                let scopes = self.snapshot_scopes.lock().unwrap();
                let scope = scopes.get(sid).ok_or(CoreError::TargetMismatch)?;
                if scope.window != window_id
                    || scope.agent != agent_id
                    || scope.generation != generation
                    || scope.cursor.as_ref().is_some_and(|c| c != cursor_id)
                    || scope.title_hash != title_hash(&current.title)
                    || scope.cdp != endpoint.is_some()
                {
                    return Err(CoreError::TargetMismatch);
                }
                if scope.cdp {
                    if !self.cdp_backend.has_viewport(window_id)
                        || required.is_some_and(|k| k != crunch_mouse_core::BackendKind::Cdp)
                    {
                        return Err(CoreError::TargetMismatch);
                    }
                    drop(scopes);
                    return BackendSelector::execute_checked_on(
                        &self.backends,
                        mode,
                        &current,
                        &action,
                        &check,
                        Some(crunch_mouse_core::BackendKind::Cdp),
                    );
                }
            }
            BackendSelector::execute_checked_on(
                &self.backends,
                mode,
                &current,
                &action,
                &check,
                required,
            )
        })();
        let mut outcome = match exec_res.and_then(|out| {
            if !out.dispatched
                && (out.side_effects.may_have_executed || out.side_effects.dispatched_to_target)
            {
                return Err(CoreError::DeliveryUncertain {
                    backend: format!("{:?}", out.backend),
                });
            }
            Ok(out)
        }) {
            Ok(out) => out,
            Err(err) => {
                let uncertain = matches!(err, CoreError::DeliveryUncertain { .. });
                if uncertain {
                    self.invalidate_pending_input(agent_id, window_id);
                }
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
                        if uncertain {
                            VerificationStatus::Unverified {
                                reason: err.to_string(),
                            }
                        } else {
                            VerificationStatus::Failed {
                                error: err.to_string(),
                            }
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

        let sent = outcome.dispatched
            && !matches!(
                outcome.verification,
                VerificationStatus::Denied { .. } | VerificationStatus::Failed { .. }
            );
        let desktop_pos = match &action {
            InputAction::Move { x, y }
            | InputAction::Click { x, y, .. }
            | InputAction::DoubleClick { x, y, .. }
            | InputAction::MouseDown { x, y, .. }
            | InputAction::MouseUp { x, y, .. }
            | InputAction::Scroll { x, y, .. } => Some(PointI32::new(
                live.client_rect.left.saturating_add(*x),
                live.client_rect.top.saturating_add(*y),
            )),
            InputAction::Drag { to_x, to_y, .. } => Some(PointI32::new(
                live.client_rect.left.saturating_add(*to_x),
                live.client_rect.top.saturating_add(*to_y),
            )),
            _ => None,
        };

        let mut interrupted = false;
        if sent {
            let route = || Route {
                window: live.clone(),
                kind: outcome.backend,
                adapter: adapter.clone(),
            };
            let mut st = self.state.lock().unwrap();
            if !self.emergency_flag.load(Ordering::SeqCst)
                && st.interruption_generation(agent_id) == generation
                && st.owner_of(window_id) == Some(agent_id)
                && st
                    .get_cursor(cursor_id)
                    .is_some_and(|c| c.agent_id == agent_id && c.target_window == binding)
            {
                let label = activity_label.unwrap_or_else(|| action.name());
                if let Some(c) = st.get_cursor_mut(cursor_id) {
                    c.target_window = Some(window_id);
                }
                st.apply_cursor_update(cursor_id, desktop_pos, &action, label);
                if matches!(
                    action,
                    InputAction::MouseDown { .. }
                        | InputAction::MouseUp { .. }
                        | InputAction::KeyDown { .. }
                        | InputAction::KeyUp { .. }
                ) {
                    let holding = st.get_cursor(cursor_id).is_some_and(|c| {
                        !c.held_keys.is_empty() || !c.buttons.pressed_buttons().is_empty()
                    });
                    self.held.update(cursor_id, holding.then(route));
                }
            } else {
                drop(st);
                interrupted = true;
                // The stop raced a single down event after the monitor drained the cursor.
                if matches!(
                    action,
                    InputAction::MouseDown { .. } | InputAction::KeyDown { .. }
                ) {
                    self.held.release_on(
                        &route(),
                        &crunch_mouse_core::HeldInputRelease {
                            agent_id: agent_id.into(),
                            cursor_id: cursor_id.into(),
                            target_window: Some(window_id),
                            position: desktop_pos.unwrap_or_default(),
                            pressed_buttons: match &action {
                                InputAction::MouseDown { button, .. } => vec![*button],
                                _ => vec![],
                            },
                            held_keys: match &action {
                                InputAction::KeyDown { key } => vec![key.clone()],
                                _ => vec![],
                            },
                        },
                    );
                }
                outcome.verification = VerificationStatus::Unverified {
                    reason: "Input interrupted after dispatch / 送信後に操作が中断されました"
                        .into(),
                };
            }
        }
        if outcome.dispatched
            && (outcome.side_effects.changed_foreground_window || previous_focus.is_some())
        {
            let foreground = self.backend.side_effect_probe().foreground_window();
            if previous_focus.zip(foreground).is_some_and(|(a, b)| a != b) {
                outcome.side_effects.changed_foreground_window = true;
            }
            if outcome.side_effects.changed_foreground_window
                && (foreground == Some(window_id.native_id())
                    || !self.backend.is_background_target(window_id))
            {
                // Keep the agent's real pause state. Only new, observed work may continue.
                self.invalidate_pending_input(agent_id, window_id);
                interrupted = true;
                let reason = "Sent once. Focus changed. Observe only and finish if confirmed. Otherwise use a fresh background snapshot_id or tree_id for the next step. Never resend. / 一度送信後に前面が変化。再送せず結果を確認し、完了なら終了。続きは背景に戻ってから新しいsnapshot_idまたはtree_idで次の操作へ。";
                let warning = &mut outcome.side_effects.focus_warning;
                *warning = Some(match warning.take() {
                    Some(native) => format!("{native} {reason}"),
                    None => reason.into(),
                });
                outcome.verification = VerificationStatus::Unverified {
                    reason: reason.into(),
                };
            }
        }
        if sent
            && !interrupted
            && (options.expect.is_some()
                || (verify_outcome
                    && !matches!(outcome.verification, VerificationStatus::Verified { .. })))
        {
            self.verify_dispatch(
                agent_id,
                cursor_id,
                &live,
                &before,
                &mut outcome,
                options,
                &check,
            );
        }
        let entry = {
            let mut st = self.state.lock().unwrap();
            let interrupted = interrupted || st.interruption_generation(agent_id) != generation;
            if recovering && sent && !interrupted && st.owner_of(window_id) == Some(agent_id) {
                st.complete_focus_check(agent_id, window_id);
            }
            if interrupted
                && sent
                && !matches!(outcome.verification, VerificationStatus::Unverified { .. })
            {
                outcome.verification = VerificationStatus::Unverified {
                    reason: "Input interrupted after dispatch / 送信後に操作が中断されました"
                        .into(),
                };
            }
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
                (!sent
                    || interrupted
                    || (options.expect.is_some()
                        && !matches!(outcome.verification, VerificationStatus::Verified { .. })))
                .then(|| "unconfirmed / 未確認".into()),
            )
        };
        self.write_audit_jsonl(&entry);
        self.sync_overlay();
        Ok(outcome)
    }

    /// Observation hint only. Dispatch still rechecks identity, focus and interruptions.
    pub fn recovery_observation(
        &self,
        agent: &str,
        window: WindowId,
        snapshot: Option<&str>,
        tree: Option<&str>,
    ) -> Option<bool> {
        let st = self.state.lock().unwrap();
        if !st.needs_focus_check(window) || st.owner_of(window) != Some(agent) {
            return None;
        }
        if st.check_agent_not_paused_or_stopped(agent).is_err() {
            return Some(false);
        }
        let generation = st.interruption_generation(agent);
        let current =
            |a: &str, w, g, background| a == agent && w == window && g == generation && background;
        Some(match (snapshot, tree) {
            (Some(id), None) => self
                .snapshot_scopes
                .lock()
                .unwrap()
                .get(id)
                .is_some_and(|s| current(&s.agent, s.window, s.generation, s.background_confirmed)),
            (None, Some(id)) => {
                self.tree_stamps.lock().unwrap().1.get(id).is_some_and(|s| {
                    current(&s.agent, s.window, s.generation, s.background_confirmed)
                })
            }
            _ => false,
        })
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
        self.check_emergency_atomic()?;
        let stop_generation = self.state.lock().unwrap().interruption_generation("").0;
        let check_stop = || {
            self.check_emergency_atomic()?;
            if self.state.lock().unwrap().interruption_generation("").0 != stop_generation {
                return Err(CoreError::TargetMismatch);
            }
            Ok(())
        };
        let file = File::open(path).map_err(|e| CoreError::IoError {
            reason: format!("open audit log '{}': {e}", path.display()),
        })?;
        let mut entries = Vec::new();
        for (idx, line_res) in BufReader::new(file).lines().enumerate() {
            check_stop()?;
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
                    check_stop()?;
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
                                    cur.position = PointI32::new(
                                        origin.0.saturating_add(*x),
                                        origin.1.saturating_add(*y),
                                    );
                                }
                                InputAction::Click { x, y, .. }
                                | InputAction::DoubleClick { x, y, .. } => {
                                    cur.position = PointI32::new(
                                        origin.0.saturating_add(*x),
                                        origin.1.saturating_add(*y),
                                    );
                                    cur.last_click_ms = Some(now);
                                    cur.last_click_pos = Some(cur.position);
                                }
                                InputAction::Drag { to_x, to_y, .. } => {
                                    cur.position = PointI32::new(
                                        origin.0.saturating_add(*to_x),
                                        origin.1.saturating_add(*to_y),
                                    );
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
                        self.wait_interruptible(step_delay)?;
                    }
                }
                self.sync_overlay();
            }
            ReplayMode::Execute => {
                self.check_emergency_atomic()?;
                for entry in &entries {
                    check_stop()?;
                    if entry.error.is_some()
                        || matches!(
                            entry.verification,
                            VerificationStatus::Failed { .. } | VerificationStatus::Denied { .. }
                        )
                    {
                        rejected += 1;
                        steps.push(ReplayStepResult {
                            seq: entry.seq,
                            agent_id: entry.agent_id.clone(),
                            action: entry.action.clone(),
                            status: ReplayStepStatus::RejectedUnauthorized,
                            reason: Some(
                                "Skipped unsuccessful delivery. / 未完了の操作をスキップしました。"
                                    .into(),
                            ),
                        });
                        continue;
                    }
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
                        let mut eligible = st.cursors().into_iter().filter(|c| {
                            c.agent_id == entry.agent_id && c.target_window == Some(wid)
                        });
                        let selected = eligible.next();
                        selected
                            .filter(|_| eligible.next().is_none())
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
                        Ok(result)
                            if result.dispatched
                                && !matches!(
                                    result.verification,
                                    VerificationStatus::Failed { .. }
                                        | VerificationStatus::Denied { .. }
                                ) =>
                        {
                            replayed += 1;
                            steps.push(ReplayStepResult {
                                seq: entry.seq,
                                agent_id: entry.agent_id.clone(),
                                action: entry.action.clone(),
                                status: ReplayStepStatus::ReplayedExecuted,
                                reason: None,
                            });
                        }
                        Ok(_) => {
                            failed += 1;
                            steps.push(ReplayStepResult {
                                seq: entry.seq,
                                agent_id: entry.agent_id.clone(),
                                action: entry.action.clone(),
                                status: ReplayStepStatus::Failed,
                                reason: Some(
                                    "Replay not dispatched / 再実行を確認できませんでした".into(),
                                ),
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

    fn invalidate_pending_input(&self, agent: &str, window: WindowId) {
        let (releases, active) = {
            let mut st = self.state.lock().unwrap();
            let active = st.check_agent_not_paused_or_stopped(agent).is_ok();
            (st.require_focus_check(agent, window), active)
        };
        self.signal.notify();
        if active {
            self.backend.stop_capture_streams(Some(agent));
        }
        self.held.release(&releases);
    }

    pub fn pause(&self, agent_id: &str) {
        let releases = {
            let mut st = self.state.lock().unwrap();
            st.pause_agent(agent_id);
            st.take_held_inputs(agent_id, None)
        };
        self.signal.notify();
        self.backend.stop_capture_streams(Some(agent_id));
        self.held.release(&releases);
        let _ = self
            .kernel_gate
            .check_step(&KernelRequest::TransitionAgent {
                agent_id: agent_id.to_string(),
                to_status: KernelAgentStatus::Paused,
            });
        self.sync_overlay();
    }

    pub fn resume(&self, agent_id: &str) -> Result<(), CoreError> {
        self.resume_if_current(agent_id, self.interruption_generation(agent_id))
    }

    pub fn resume_if_current(
        &self,
        agent_id: &str,
        generation: (u64, u64),
    ) -> Result<(), CoreError> {
        self.check_emergency_atomic()?;
        if self.interruption_generation(agent_id) != generation {
            return Err(CoreError::TargetMismatch);
        }
        self.gate_step(
            "resume",
            KernelRequest::TransitionAgent {
                agent_id: agent_id.to_string(),
                to_status: KernelAgentStatus::Idle,
            },
        )?;
        let mut st = self.state.lock().unwrap();
        if st.interruption_generation(agent_id) != generation {
            return Err(CoreError::TargetMismatch);
        }
        st.resume_agent(agent_id)?;
        drop(st);
        self.sync_overlay();
        Ok(())
    }

    /// Triggers global emergency stop immediately (FR-027).
    pub fn emergency_stop(&self, reason: &str) -> usize {
        self.emergency_flag.store(true, Ordering::SeqCst);
        let _stop = self.stop_serial.lock().unwrap();
        self.emergency_flag.store(true, Ordering::SeqCst);
        let releases = self.state.lock().unwrap().trigger_emergency_stop(reason);
        self.signal.notify();
        self.backend.stop_capture_streams(None);
        self.held.release(&releases);
        let _ = self.kernel_gate.check_step(&KernelRequest::EmergencyStop {
            reason: reason.to_string(),
        });
        let count = releases.len();
        self.sync_overlay();
        count
    }

    pub fn reset_emergency_stop(&self) {
        let _ = self.try_reset_emergency_stop();
    }

    pub fn try_reset_emergency_stop(&self) -> Result<(), CoreError> {
        self.try_reset_emergency_stop_if_current(self.interruption_generation("").0)
    }

    pub fn try_reset_emergency_stop_if_current(
        &self,
        stop_generation: u64,
    ) -> Result<(), CoreError> {
        let _stop = self.stop_serial.lock().unwrap();
        if self.interruption_generation("").0 != stop_generation {
            return Err(CoreError::TargetMismatch);
        }
        self.gate_step("reset_emergency_stop", KernelRequest::ResetEmergencyStop)?;
        let mut st = self.state.lock().unwrap();
        st.reset_emergency_stop();
        self.emergency_flag.store(false, Ordering::SeqCst);
        drop(st);
        self.sync_overlay();
        Ok(())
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

fn take_interrupted_inputs(
    st: &mut EngineState,
    transitions: &[PreemptionTransition],
) -> Vec<crunch_mouse_core::HeldInputRelease> {
    let mut releases = Vec::new();
    for transition in transitions {
        match transition {
            PreemptionTransition::PausedByHuman { agent_id, .. }
            | PreemptionTransition::AbortedByHuman { agent_id, .. } => {
                releases.extend(st.take_held_inputs(agent_id, None))
            }
            PreemptionTransition::AutoResumed { .. } => {}
        }
    }
    releases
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
            x.saturating_add(pad).min(cw),
            y.saturating_add(pad).min(ch),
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

#[cfg(test)]
#[test]
fn pending_cursor_action_does_not_cross_a_pause_and_resume() {
    let rt = MouseRuntime::with_backend(
        crate::StubPlatformBackend::new("fixture"),
        RuntimeConfig {
            enable_hotkey: false,
            enable_human_monitor: false,
            enable_overlay: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );
    let cid = rt
        .create_cursor("agent", None, None, None)
        .unwrap()
        .cursor_id;
    thread::scope(|scope| {
        let lock = rt.operation_order.enter(WindowId::new(9, 2, 3), Some(&cid));
        let op = scope.spawn(|| {
            rt.execute_action(
                "agent",
                &cid,
                WindowId::new(1, 2, 3),
                InputAction::Move { x: 1, y: 2 },
                None,
                false,
            )
        });
        let end = Instant::now() + Duration::from_secs(1);
        while rt.operation_order.len() == 1 && Instant::now() < end {
            thread::yield_now();
        }
        assert_eq!(rt.operation_order.len(), 2);
        rt.pause("agent");
        rt.resume("agent").unwrap();
        drop(lock);
        // The request must be rejected even before attempting to find a native window.
        assert!(matches!(op.join().unwrap(), Err(CoreError::TargetMismatch)));
    });
}
