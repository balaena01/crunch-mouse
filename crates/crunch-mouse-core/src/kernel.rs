use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::cursor::CursorStatus;
use crate::error::CoreError;
use crate::mode::OperationMode;
use crate::resources::{LockMode, ResourceKind, ResourceManager};

/// Active decision kernel backing authorization & resource transitions (FR-020).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelMode {
    Lean4,
    #[default]
    RustMirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelAgentStatus {
    Idle,
    Working,
    Paused,
    PausedByHuman,
    Stopped,
    EmergencyStopped,
}

impl From<CursorStatus> for KernelAgentStatus {
    fn from(s: CursorStatus) -> Self {
        match s {
            CursorStatus::Idle => Self::Idle,
            CursorStatus::Working => Self::Working,
            CursorStatus::Paused => Self::Paused,
            CursorStatus::PausedByHuman => Self::PausedByHuman,
            CursorStatus::Stopped => Self::Stopped,
        }
    }
}

/// 1-to-1 serialized request schema matching `kernel/Main.lean`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KernelRequest {
    RegisterAgent {
        agent_id: String,
        allow_all_windows: bool,
        allowed_windows: Vec<String>,
    },
    AssignWindow {
        agent_id: String,
        window_id: String,
    },
    UnassignWindow {
        agent_id: String,
        window_id: String,
    },
    AcquireResource {
        agent_id: String,
        resource: KernelResource,
        lock_mode: LockMode,
    },
    RegisterWait {
        agent_id: String,
        resource: KernelResource,
    },
    ReleaseResource {
        agent_id: String,
        resource: KernelResource,
    },
    ReleaseAgent {
        agent_id: String,
    },
    ExecuteAction {
        agent_id: String,
        window_id: String,
        requires_physical_input: bool,
    },
    HandoffWindow {
        from_agent_id: String,
        to_agent_id: String,
        window_id: String,
    },
    TransitionAgent {
        agent_id: String,
        to_status: KernelAgentStatus,
    },
    EmergencyStop {
        reason: String,
    },
    ResetEmergencyStop,
    SetMode {
        mode: OperationMode,
    },
}

/// Canonical resource representation sent to the Lean 4 kernel (`kernel/Main.lean`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KernelResource {
    Window { window_id: String },
    UiElement { window_id: String, element_id: String },
    Process { pid: u32 },
    AppSession { app_name: String },
    Clipboard,
    ForegroundFocus,
    PhysicalInput,
    DisplayConfiguration,
}

impl From<&ResourceKind> for KernelResource {
    fn from(r: &ResourceKind) -> Self {
        match r {
            ResourceKind::Window { window_id } => Self::Window {
                window_id: window_id.canonical(),
            },
            ResourceKind::UiElement {
                window_id,
                element_id,
            } => Self::UiElement {
                window_id: window_id.canonical(),
                element_id: element_id.clone(),
            },
            ResourceKind::Process { pid } => Self::Process { pid: *pid },
            ResourceKind::AppSession { app_name } => Self::AppSession {
                app_name: app_name.clone(),
            },
            ResourceKind::Clipboard => Self::Clipboard,
            ResourceKind::ForegroundFocus => Self::ForegroundFocus,
            ResourceKind::PhysicalInput => Self::PhysicalInput,
            ResourceKind::DisplayConfiguration => Self::DisplayConfiguration,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum KernelDecision {
    Accept,
    Reject { reason: String },
}

/// Status & boundary disclosure for the formal verification kernel (FR-020).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelStatus {
    pub kernel_mode: KernelMode,
    pub binary_path: Option<String>,
    pub checks_total: u64,
    pub accepts: u64,
    pub rejects: u64,
    pub avg_latency_ms: f64,
    pub p95_latency_ms: f64,
    pub proven_theorems: Vec<String>,
    pub formal_guarantee_boundary: Vec<String>,
    pub os_runtime_boundary: Vec<String>,
}

pub fn default_proven_theorems() -> Vec<String> {
    vec![
        "no_double_exclusive_acquire".into(),
        "unauthorized_execute_rejected / unauthorized_acquire_rejected".into(),
        "acyclic_wait_graph_register / acyclic_wait_graph_acquire".into(),
        "stopped_agent_execute_rejected / stopped_agent_acquire_rejected".into(),
        "released_resource_rejected / execute_after_release_rejected".into(),
        "strict_isolated_no_physical_input / strict_isolated_no_physical_action".into(),
        "valid_agent_transition / atomic_handoff_preserves_single_owner".into(),
    ]
}

pub fn default_formal_guarantee_boundary() -> Vec<String> {
    vec![
        "Exclusive resource non-overlap across all accepted transitions".into(),
        "Unauthorized agent/window/resource denial".into(),
        "Wait-for graph cycle (deadlock) rejection".into(),
        "Stopped/paused/human-paused/emergency-stopped agent blocking".into(),
        "Released resource post-release denial".into(),
        "STRICT_ISOLATED ban on PhysicalInput, ForegroundFocus, and Clipboard".into(),
        "Valid agent status transitions and atomic single-owner window handoff".into(),
    ]
}

pub fn os_runtime_boundary_for_platform(platform: &str) -> Vec<String> {
    match platform {
        "windows" => vec![
            "Win32 PostMessageW / UI Automation delivery inside target processes".into(),
            "UIPI elevation boundaries and UAC secure desktop restrictions".into(),
            "DWM / Windows Graphics Capture surface availability and DRM affinity".into(),
            "External application rendering, custom UI frameworks, and IME behavior".into(),
        ],
        "linux" => vec![
            "AT-SPI2 D-Bus accessibility delivery and X11/Wayland compositor event routing".into(),
            "PolicyKit / root elevation boundaries and Wayland portal consent prompts".into(),
            "XComposite / PipeWire ScreenCast capture surface availability and DRM protection".into(),
            "External application rendering, custom UI frameworks, and IME behavior".into(),
        ],
        "macos" => vec![
            "AXUIElement Accessibility / Quartz event delivery inside target processes".into(),
            "TCC Accessibility & Screen Recording permissions, sandboxing, and code signing".into(),
            "ScreenCaptureKit surface availability across Spaces and DRM-protected content".into(),
            "External application rendering, custom UI frameworks, and IME behavior".into(),
        ],
        _ => vec![
            "OS-native input and accessibility delivery inside target processes".into(),
            "OS privilege elevation, sandbox, and consent boundaries (UAC / PolicyKit / TCC)".into(),
            "Compositor window capture surface availability and DRM protection".into(),
            "External application rendering, custom UI frameworks, and IME behavior".into(),
        ],
    }
}

pub fn default_os_runtime_boundary() -> Vec<String> {
    os_runtime_boundary_for_platform(std::env::consts::OS)
}

/// Gate invoked before every state-mutating GUI operation or lock change (FR-020).
pub trait KernelGate: Send + Sync {
    fn mode(&self) -> KernelMode;
    fn check_step(&self, req: &KernelRequest) -> Result<KernelDecision, CoreError>;
    fn reset(&self, mode: OperationMode) -> Result<(), CoreError>;
    fn status(&self) -> KernelStatus;
}

/// Pure-Rust mirror of `kernel/CrunchMouseKernel/Model.lean`, used as fallback when
/// no compiled `crunch-mouse-kernel` binary is present.
pub struct RustMirrorGate {
    inner: Mutex<MirrorInner>,
}

struct MirrorAgent {
    status: KernelAgentStatus,
    allow_all_windows: bool,
    allowed_windows: HashSet<String>,
}

struct MirrorInner {
    mode: OperationMode,
    emergency_stopped: bool,
    agents: HashMap<String, MirrorAgent>,
    resources: ResourceManager,
    checks_total: u64,
    accepts: u64,
    rejects: u64,
    latencies_ms: Vec<f64>,
}

impl RustMirrorGate {
    pub fn new(mode: OperationMode) -> Self {
        Self {
            inner: Mutex::new(MirrorInner {
                mode,
                emergency_stopped: false,
                agents: HashMap::new(),
                resources: ResourceManager::new(),
                checks_total: 0,
                accepts: 0,
                rejects: 0,
                latencies_ms: Vec::new(),
            }),
        }
    }

    fn to_resource_kind(res: &KernelResource) -> ResourceKind {
        match res {
            KernelResource::Window { window_id } => ResourceKind::Window {
                window_id: window_id.parse().unwrap_or(crate::WindowId::new(0, 0, 0)),
            },
            KernelResource::UiElement {
                window_id,
                element_id,
            } => ResourceKind::UiElement {
                window_id: window_id.parse().unwrap_or(crate::WindowId::new(0, 0, 0)),
                element_id: element_id.clone(),
            },
            KernelResource::Process { pid } => ResourceKind::Process { pid: *pid },
            KernelResource::AppSession { app_name } => ResourceKind::AppSession {
                app_name: app_name.clone(),
            },
            KernelResource::Clipboard => ResourceKind::Clipboard,
            KernelResource::ForegroundFocus => ResourceKind::ForegroundFocus,
            KernelResource::PhysicalInput => ResourceKind::PhysicalInput,
            KernelResource::DisplayConfiguration => ResourceKind::DisplayConfiguration,
        }
    }

    fn is_active(st: KernelAgentStatus) -> bool {
        matches!(st, KernelAgentStatus::Idle | KernelAgentStatus::Working)
    }

    fn valid_transition(from: KernelAgentStatus, to: KernelAgentStatus) -> bool {
        use KernelAgentStatus::*;
        matches!(
            (from, to),
            (Idle, Idle | Working | Paused | PausedByHuman | Stopped | EmergencyStopped)
                | (Working, Working | Idle | Paused | PausedByHuman | Stopped | EmergencyStopped)
                | (Paused, Paused | Idle | Stopped | EmergencyStopped)
                | (PausedByHuman, PausedByHuman | Idle | Paused | Stopped | EmergencyStopped)
                | (Stopped, Stopped | EmergencyStopped)
                | (EmergencyStopped, EmergencyStopped | Idle | Paused)
        )
    }
}

impl KernelGate for RustMirrorGate {
    fn mode(&self) -> KernelMode {
        KernelMode::RustMirror
    }

    fn check_step(&self, req: &KernelRequest) -> Result<KernelDecision, CoreError> {
        let t0 = Instant::now();
        let mut st = self.inner.lock().unwrap();
        let decision = match req {
            KernelRequest::SetMode { mode } => {
                st.mode = *mode;
                KernelDecision::Accept
            }
            KernelRequest::EmergencyStop { .. } => {
                st.emergency_stopped = true;
                for a in st.agents.values_mut() {
                    a.status = KernelAgentStatus::EmergencyStopped;
                }
                KernelDecision::Accept
            }
            KernelRequest::ResetEmergencyStop => {
                st.emergency_stopped = false;
                for a in st.agents.values_mut() {
                    if a.status == KernelAgentStatus::EmergencyStopped {
                        a.status = KernelAgentStatus::Idle;
                    }
                }
                KernelDecision::Accept
            }
            KernelRequest::RegisterAgent {
                agent_id,
                allow_all_windows,
                allowed_windows,
            } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else {
                    let prev_status = st
                        .agents
                        .get(agent_id)
                        .map(|a| a.status)
                        .unwrap_or(KernelAgentStatus::Idle);
                    st.agents.insert(
                        agent_id.clone(),
                        MirrorAgent {
                            status: prev_status,
                            allow_all_windows: *allow_all_windows,
                            allowed_windows: allowed_windows.iter().cloned().collect(),
                        },
                    );
                    KernelDecision::Accept
                }
            }
            KernelRequest::AssignWindow {
                agent_id,
                window_id,
            } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else if !st.agents.get(agent_id).is_some_and(|a| Self::is_active(a.status)) {
                    KernelDecision::Reject {
                        reason: "agent_not_active_or_unregistered".into(),
                    }
                } else {
                    let rk = Self::to_resource_kind(&KernelResource::Window {
                        window_id: window_id.clone(),
                    });
                    let mode = st.mode;
                    match st
                        .resources
                        .acquire(agent_id, rk, LockMode::ExclusiveWrite, mode, 0)
                    {
                        Ok(_) => {
                            if let Some(a) = st.agents.get_mut(agent_id) {
                                a.allowed_windows.insert(window_id.clone());
                            }
                            KernelDecision::Accept
                        }
                        Err(e) => KernelDecision::Reject {
                            reason: e.to_string(),
                        },
                    }
                }
            }
            KernelRequest::UnassignWindow {
                agent_id,
                window_id,
            } => {
                let rk = Self::to_resource_kind(&KernelResource::Window {
                    window_id: window_id.clone(),
                });
                let _ = st.resources.release(agent_id, &rk);
                if let Some(a) = st.agents.get_mut(agent_id) {
                    a.allowed_windows.remove(window_id);
                }
                KernelDecision::Accept
            }
            KernelRequest::AcquireResource {
                agent_id,
                resource,
                lock_mode,
            } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else {
                    let rk = Self::to_resource_kind(resource);
                    if st.mode == OperationMode::StrictIsolated
                        && rk.is_forbidden_in_strict_isolated()
                    {
                        KernelDecision::Reject {
                            reason: "strict_isolated_forbids_physical_resource".into(),
                        }
                    } else if let Some(a) = st.agents.get(agent_id) {
                        if !Self::is_active(a.status) {
                            KernelDecision::Reject {
                                reason: "agent_not_active".into(),
                            }
                        } else {
                            let permitted = match resource {
                                KernelResource::Window { window_id }
                                | KernelResource::UiElement { window_id, .. } => {
                                    a.allow_all_windows || a.allowed_windows.contains(window_id)
                                }
                                _ => true,
                            };
                            if !permitted {
                                KernelDecision::Reject {
                                    reason: "unauthorized_resource".into(),
                                }
                            } else {
                                let mode = st.mode;
                                match st.resources.acquire(agent_id, rk, *lock_mode, mode, 0) {
                                    Ok(_) => KernelDecision::Accept,
                                    Err(e) => KernelDecision::Reject {
                                        reason: e.to_string(),
                                    },
                                }
                            }
                        }
                    } else {
                        KernelDecision::Reject {
                            reason: "agent_not_registered".into(),
                        }
                    }
                }
            }
            KernelRequest::RegisterWait { agent_id, resource } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else {
                    let rk = Self::to_resource_kind(resource);
                    match st.resources.register_wait(agent_id, &rk) {
                        Ok(()) => KernelDecision::Accept,
                        Err(e) => KernelDecision::Reject {
                            reason: e.to_string(),
                        },
                    }
                }
            }
            KernelRequest::ReleaseResource { agent_id, resource } => {
                let rk = Self::to_resource_kind(resource);
                let _ = st.resources.release(agent_id, &rk);
                KernelDecision::Accept
            }
            KernelRequest::ReleaseAgent { agent_id } => {
                let _ = st.resources.release_all_for_agent(agent_id);
                KernelDecision::Accept
            }
            KernelRequest::ExecuteAction {
                agent_id,
                window_id,
                requires_physical_input,
            } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else if st.mode == OperationMode::StrictIsolated && *requires_physical_input {
                    KernelDecision::Reject {
                        reason: "strict_isolated_forbids_physical_input".into(),
                    }
                } else {
                    let held = {
                        let rk = Self::to_resource_kind(&KernelResource::Window {
                            window_id: window_id.clone(),
                        });
                        st.resources
                            .snapshot()
                            .iter()
                            .any(|g| g.resource == rk && g.holder == *agent_id)
                    };
                    match st.agents.get_mut(agent_id) {
                        None => KernelDecision::Reject {
                            reason: "agent_not_registered".into(),
                        },
                        Some(a) if !Self::is_active(a.status) => KernelDecision::Reject {
                            reason: "agent_not_active".into(),
                        },
                        Some(a)
                            if !(a.allow_all_windows || a.allowed_windows.contains(window_id)) =>
                        {
                            KernelDecision::Reject {
                                reason: "unauthorized_window".into(),
                            }
                        }
                        Some(_) if !held => KernelDecision::Reject {
                            reason: "resource_not_held".into(),
                        },
                        Some(a) => {
                            a.status = KernelAgentStatus::Working;
                            KernelDecision::Accept
                        }
                    }
                }
            }
            KernelRequest::HandoffWindow {
                from_agent_id,
                to_agent_id,
                window_id,
            } => {
                if st.emergency_stopped {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else if from_agent_id == to_agent_id {
                    KernelDecision::Reject {
                        reason: "handoff_same_agent".into(),
                    }
                } else if !st.agents.contains_key(from_agent_id) {
                    KernelDecision::Reject {
                        reason: "from_agent_not_registered".into(),
                    }
                } else if !st
                    .agents
                    .get(to_agent_id)
                    .is_some_and(|a| Self::is_active(a.status))
                {
                    KernelDecision::Reject {
                        reason: "to_agent_not_active_or_unregistered".into(),
                    }
                } else {
                    let rk = Self::to_resource_kind(&KernelResource::Window {
                        window_id: window_id.clone(),
                    });
                    let from_holds_excl = st.resources.snapshot().iter().any(|g| {
                        g.resource == rk
                            && g.holder == *from_agent_id
                            && g.mode == LockMode::ExclusiveWrite
                    });
                    if !from_holds_excl {
                        KernelDecision::Reject {
                            reason: "from_agent_does_not_hold_exclusive_window".into(),
                        }
                    } else {
                        let _ = st.resources.release(from_agent_id, &rk);
                        let mode = st.mode;
                        match st
                            .resources
                            .acquire(to_agent_id, rk, LockMode::ExclusiveWrite, mode, 0)
                        {
                            Ok(_) => {
                                if let Some(a) = st.agents.get_mut(to_agent_id) {
                                    a.allowed_windows.insert(window_id.clone());
                                }
                                KernelDecision::Accept
                            }
                            Err(e) => KernelDecision::Reject {
                                reason: e.to_string(),
                            },
                        }
                    }
                }
            }
            KernelRequest::TransitionAgent {
                agent_id,
                to_status,
            } => {
                if st.emergency_stopped
                    && !matches!(
                        to_status,
                        KernelAgentStatus::EmergencyStopped | KernelAgentStatus::Stopped
                    )
                {
                    KernelDecision::Reject {
                        reason: "emergency_stop_active".into(),
                    }
                } else if let Some(a) = st.agents.get_mut(agent_id) {
                    if Self::valid_transition(a.status, *to_status) {
                        a.status = *to_status;
                        KernelDecision::Accept
                    } else {
                        KernelDecision::Reject {
                            reason: "invalid_agent_transition".into(),
                        }
                    }
                } else {
                    KernelDecision::Reject {
                        reason: "agent_not_registered".into(),
                    }
                }
            }
        };

        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        st.checks_total += 1;
        match decision {
            KernelDecision::Accept => st.accepts += 1,
            KernelDecision::Reject { .. } => st.rejects += 1,
        }
        if st.latencies_ms.len() < 4096 {
            st.latencies_ms.push(ms);
        }
        Ok(decision)
    }

    fn reset(&self, mode: OperationMode) -> Result<(), CoreError> {
        let mut st = self.inner.lock().unwrap();
        st.mode = mode;
        st.emergency_stopped = false;
        st.agents.clear();
        st.resources = ResourceManager::new();
        Ok(())
    }

    fn status(&self) -> KernelStatus {
        let st = self.inner.lock().unwrap();
        let (avg, p95) = compute_avg_p95(&st.latencies_ms);
        KernelStatus {
            kernel_mode: KernelMode::RustMirror,
            binary_path: None,
            checks_total: st.checks_total,
            accepts: st.accepts,
            rejects: st.rejects,
            avg_latency_ms: avg,
            p95_latency_ms: p95,
            proven_theorems: default_proven_theorems(),
            formal_guarantee_boundary: default_formal_guarantee_boundary(),
            os_runtime_boundary: default_os_runtime_boundary(),
        }
    }
}

pub fn compute_avg_p95(samples: &[f64]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg = sorted.iter().sum::<f64>() / sorted.len() as f64;
    let idx = ((sorted.len() as f64) * 0.95).ceil() as usize;
    let p95 = sorted[idx.saturating_sub(1).min(sorted.len() - 1)];
    ((avg * 1000.0).round() / 1000.0, (p95 * 1000.0).round() / 1000.0)
}
