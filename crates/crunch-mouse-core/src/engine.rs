use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::{BackendKind, InputAction, VerificationStatus};
use crate::coords::{PointI32, SnapshotMeta, SnapshotValidator};
use crate::cursor::{
    CharacterProfile, CursorColor, CursorStatus, DragState, MouseButton, VirtualCursor,
};
use crate::dialog::{validate_dialog_inheritance, DialogInfo, DialogInheritancePolicy};
use crate::error::CoreError;
use crate::human::{
    AcquiredWindowTarget, HumanActivitySample, HumanPauseRecord, HumanPreemptionTracker,
    PreemptionTransition, ResumePolicy,
};
use crate::kernel::KernelMode;
use crate::mode::OperationMode;
use crate::permissions::{AgentPermissions, AllowedOp};
use crate::resources::{LockGrant, LockMode, ResourceKind, ResourceManager};
use crate::window::{WindowId, WindowInfo};

const MAX_AUDIT_RING: usize = 2048;
const MAX_EVENT_RING: usize = 2048;

/// Held virtual input states that must be released during emergency stop or abnormal-exit cleanup (FR-019 / FR-027).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldInputRelease {
    pub cursor_id: String,
    pub agent_id: String,
    pub target_window: Option<WindowId>,
    pub position: PointI32,
    pub pressed_buttons: Vec<MouseButton>,
    pub held_keys: Vec<String>,
}

/// Outcome returned after an atomic inter-agent GUI handoff (Phase 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffOutcome {
    pub window_id: WindowId,
    pub canonical_window_id: String,
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub to_task_id: Option<String>,
    pub to_cursor_id: String,
    pub released_held_inputs: usize,
    pub note: Option<String>,
    pub kernel_mode: KernelMode,
}

/// Structured audit log record (FR-029 / FR-030).
///
/// Never stores plaintext when `sensitive == true` or UIA `IsPassword` is detected (`[REDACTED]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub agent_id: String,
    pub task_id: Option<String>,
    pub target_window: Option<WindowId>,
    pub action: String,
    pub detail: String,
    pub backend: Option<BackendKind>,
    pub kernel_mode: KernelMode,
    pub verification: VerificationStatus,
    pub resource_locks: Vec<String>,
    pub latency_ms: f64,
    pub error: Option<String>,
    /// Structured action payload for replay (FR-030). Strictly `None` when redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_payload: Option<InputAction>,
}

/// Sequenced engine event wrapper for polling/streaming (FR-023).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: u64,
    pub timestamp_ms: u64,
    #[serde(flatten)]
    pub event: EngineEvent,
}

/// Engine event notification kinds covering all FR-023 requirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EngineEvent {
    CursorCreated {
        cursor_id: String,
        agent_id: String,
    },
    CursorDestroyed {
        cursor_id: String,
        agent_id: String,
    },
    ActionStarted {
        agent_id: String,
        cursor_id: String,
        window_id: WindowId,
        action: String,
    },
    ActionEnded {
        agent_id: String,
        cursor_id: String,
        window_id: WindowId,
        action: String,
        backend: Option<BackendKind>,
        verification: VerificationStatus,
    },
    WindowStateChanged {
        window_id: WindowId,
        change: String,
    },
    WindowAcquired {
        window_id: WindowId,
        agent_id: String,
    },
    WindowReleased {
        window_id: WindowId,
        agent_id: String,
    },
    WindowAssigned {
        window_id: WindowId,
        agent_id: String,
        task_id: Option<String>,
    },
    WindowUnassigned {
        window_id: WindowId,
        agent_id: String,
    },
    WindowHandoff {
        window_id: WindowId,
        from_agent_id: String,
        to_agent_id: String,
        to_task_id: Option<String>,
        note: Option<String>,
    },
    TaskProgressUpdated {
        agent_id: String,
        cursor_id: String,
        task_id: Option<String>,
        progress: Option<u8>,
        activity_label: String,
    },
    ResourceAcquired {
        agent_id: String,
        resource: ResourceKind,
        lock_mode: LockMode,
    },
    ResourceReleased {
        agent_id: String,
        resource: ResourceKind,
        reason: String,
    },
    HumanIntervention {
        agent_id: String,
        window_id: WindowId,
        policy: ResumePolicy,
        reason: String,
    },
    HumanAutoResumed {
        agent_id: String,
        window_id: WindowId,
        idle_ms: u64,
    },
    ActionFailed {
        agent_id: String,
        window_id: Option<WindowId>,
        action: String,
        error: String,
    },
    PermissionRequested {
        agent_id: String,
        operation: String,
        reason: String,
    },
    AgentPaused {
        agent_id: String,
        reason: String,
    },
    AgentResumed {
        agent_id: String,
    },
    TaskStopped {
        agent_id: String,
        reason: String,
    },
    EmergencyStopTriggered {
        reason: String,
    },
    EmergencyStopReset,
    SecurityDenied {
        agent_id: String,
        operation: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub mode: OperationMode,
    pub kernel_mode: KernelMode,
    pub emergency_stopped: bool,
    pub emergency_stop_reason: Option<String>,
    pub cursors: Vec<VirtualCursor>,
    pub window_owners: Vec<(WindowId, String)>,
    pub locks: Vec<LockGrant>,
    pub paused_agents: Vec<String>,
    pub human_paused_agents: Vec<HumanPauseRecord>,
    pub dialog_inheritance: DialogInheritancePolicy,
    pub audit_count: usize,
    pub event_count: usize,
}

/// Pure, Win32-independent state machine for crunch-mouse (Phase 1 + Phase 2 + Phase 3).
#[derive(Debug)]
pub struct EngineState {
    mode: OperationMode,
    kernel_mode: KernelMode,
    emergency_stopped: bool,
    emergency_stop_reason: Option<String>,
    cursors: HashMap<String, VirtualCursor>,
    window_owners: HashMap<WindowId, String>,
    focus_checks: HashSet<WindowId>,
    resources: ResourceManager,
    paused_agents: HashSet<String>,
    stop_generation: u64,
    interruptions: HashMap<String, u64>,
    human_preemption: HumanPreemptionTracker,
    dialog_policy: DialogInheritancePolicy,
    agent_last_seen_ms: HashMap<String, u64>,
    snapshots: HashMap<String, SnapshotMeta>,
    next_cursor_seq: u64,
    next_snapshot_gen: u64,
    next_audit_seq: u64,
    next_event_seq: u64,
    audit_log: VecDeque<AuditEntry>,
    events: VecDeque<EventRecord>,
}

impl Default for EngineState {
    fn default() -> Self {
        Self::new(OperationMode::StrictIsolated)
    }
}

impl EngineState {
    pub fn new(mode: OperationMode) -> Self {
        Self {
            mode,
            kernel_mode: KernelMode::RustMirror,
            emergency_stopped: false,
            emergency_stop_reason: None,
            cursors: HashMap::new(),
            window_owners: HashMap::new(),
            focus_checks: HashSet::new(),
            resources: ResourceManager::new(),
            paused_agents: HashSet::new(),
            stop_generation: 0,
            interruptions: HashMap::new(),
            human_preemption: HumanPreemptionTracker::default(),
            dialog_policy: DialogInheritancePolicy::default(),
            agent_last_seen_ms: HashMap::new(),
            snapshots: HashMap::new(),
            next_cursor_seq: 0,
            next_snapshot_gen: 0,
            next_audit_seq: 0,
            next_event_seq: 0,
            audit_log: VecDeque::with_capacity(256),
            events: VecDeque::with_capacity(256),
        }
    }

    pub fn mode(&self) -> OperationMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: OperationMode) {
        self.mode = mode;
    }

    pub fn kernel_mode(&self) -> KernelMode {
        self.kernel_mode
    }

    pub fn set_kernel_mode(&mut self, mode: KernelMode) {
        self.kernel_mode = mode;
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.emergency_stopped
    }

    pub fn emergency_stop_reason(&self) -> Option<&str> {
        self.emergency_stop_reason.as_deref()
    }

    pub fn dialog_policy(&self) -> DialogInheritancePolicy {
        self.dialog_policy
    }

    pub fn set_dialog_policy(&mut self, policy: DialogInheritancePolicy) {
        self.dialog_policy = policy;
    }

    pub fn set_default_resume_policy(&mut self, policy: ResumePolicy) {
        self.human_preemption.set_default_policy(policy);
    }

    pub fn set_agent_resume_policy(&mut self, agent_id: &str, policy: ResumePolicy) {
        self.human_preemption.set_agent_policy(agent_id, policy);
    }

    pub fn touch_agent(&mut self, agent_id: &str) {
        self.agent_last_seen_ms
            .insert(agent_id.to_string(), Self::now_ms());
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn push_event(&mut self, event: EngineEvent) {
        self.next_event_seq += 1;
        let rec = EventRecord {
            seq: self.next_event_seq,
            timestamp_ms: Self::now_ms(),
            event,
        };
        if self.events.len() >= MAX_EVENT_RING {
            self.events.pop_front();
        }
        self.events.push_back(rec);
    }

    pub fn emit_event(&mut self, event: EngineEvent) {
        self.push_event(event);
    }

    /// Creates a new independent virtual cursor (FR-001 / FR-002).
    pub fn create_cursor(
        &mut self,
        agent_id: impl Into<String>,
        color: Option<CursorColor>,
        permissions: Option<AgentPermissions>,
        task_id: Option<String>,
    ) -> Result<VirtualCursor, CoreError> {
        self.create_cursor_with_profile(agent_id, color, permissions, task_id, None, None)
    }

    /// Creates a character-branded virtual cursor with optional portrait icon and progress (Phase 3).
    pub fn create_cursor_with_profile(
        &mut self,
        agent_id: impl Into<String>,
        color: Option<CursorColor>,
        permissions: Option<AgentPermissions>,
        task_id: Option<String>,
        character: Option<CharacterProfile>,
        task_progress: Option<u8>,
    ) -> Result<VirtualCursor, CoreError> {
        self.ensure_not_stopped()?;
        let agent_id = agent_id.into();
        self.touch_agent(&agent_id);
        let seq = self.next_cursor_seq;
        self.next_cursor_seq += 1;
        let cursor_id = format!("cur-{seq}");
        let chosen_color = color.unwrap_or_else(|| CursorColor::for_index(seq as usize));
        let mut cursor = VirtualCursor::new(&agent_id, &cursor_id, chosen_color);
        if let Some(perms) = permissions {
            cursor.permissions = perms;
        }
        cursor.task_id = task_id;
        cursor.task_progress = task_progress.map(|p| p.min(100));
        if let Some(prof) = character {
            cursor.apply_character_profile(&prof);
        }
        if self.human_preemption.pause_record(&agent_id).is_some() {
            cursor.status = CursorStatus::PausedByHuman;
        } else if self.paused_agents.contains(&agent_id) {
            cursor.status = CursorStatus::Paused;
        }
        self.cursors.insert(cursor_id.clone(), cursor.clone());
        self.push_event(EngineEvent::CursorCreated {
            cursor_id,
            agent_id,
        });
        Ok(cursor)
    }

    /// Destroys a virtual cursor and returns any held inputs that need clean release (FR-019).
    pub fn destroy_cursor(&mut self, cursor_id: &str) -> Result<HeldInputRelease, CoreError> {
        let cursor = self
            .cursors
            .remove(cursor_id)
            .ok_or_else(|| CoreError::CursorNotFound {
                cursor_id: cursor_id.to_string(),
            })?;
        let release = HeldInputRelease {
            cursor_id: cursor.cursor_id.clone(),
            agent_id: cursor.agent_id.clone(),
            target_window: cursor.target_window,
            position: cursor.position,
            pressed_buttons: cursor.buttons.pressed_buttons(),
            held_keys: cursor.held_keys.clone(),
        };
        self.push_event(EngineEvent::CursorDestroyed {
            cursor_id: cursor.cursor_id,
            agent_id: cursor.agent_id,
        });
        Ok(release)
    }

    pub fn get_cursor(&self, cursor_id: &str) -> Option<&VirtualCursor> {
        self.cursors.get(cursor_id)
    }

    pub fn get_cursor_mut(&mut self, cursor_id: &str) -> Option<&mut VirtualCursor> {
        self.cursors.get_mut(cursor_id)
    }

    pub fn cursors(&self) -> Vec<VirtualCursor> {
        let mut list: Vec<_> = self.cursors.values().cloned().collect();
        list.sort_by(|a, b| a.cursor_id.cmp(&b.cursor_id));
        list
    }

    pub fn set_cursor_visible(
        &mut self,
        cursor_id: &str,
        visible: bool,
    ) -> Result<VirtualCursor, CoreError> {
        let cursor =
            self.cursors
                .get_mut(cursor_id)
                .ok_or_else(|| CoreError::CursorNotFound {
                    cursor_id: cursor_id.to_string(),
                })?;
        cursor.visible = visible;
        Ok(cursor.clone())
    }

    /// A typed window grant and a normal acquisition must respect the same process owner.
    pub fn check_process_scope(
        &self,
        agent_id: &str,
        resource: &ResourceKind,
        mode: LockMode,
    ) -> Result<(), CoreError> {
        if mode != LockMode::ExclusiveWrite {
            return Ok(());
        }
        let conflict = match resource {
            ResourceKind::Window { window_id } | ResourceKind::UiElement { window_id, .. } => {
                self.resources.conflicting_process_holder(agent_id, window_id.pid)
            }
            ResourceKind::Process { pid } => self.window_owners.iter()
                .find(|(wid, owner)| wid.pid == *pid && owner.as_str() != agent_id)
                .map(|(_, owner)| owner.clone()),
            _ => None,
        };
        if let Some(holder) = conflict {
            return Err(CoreError::ResourceLocked {
                resource: resource.canonical(),
                holders: holder,
                requested_mode: "exclusive_write".into(),
            });
        }
        Ok(())
    }

    /// Explain a kernel rejection without mutating an existing lock or cursor binding.
    pub fn check_resource(
        &self,
        agent_id: &str,
        resource: &ResourceKind,
        mode: LockMode,
    ) -> Result<(), CoreError> {
        self.check_agent_not_paused_or_stopped(agent_id)?;
        self.check_process_scope(agent_id, resource, mode)?;
        self.resources
            .check_acquire(agent_id, resource, mode, self.mode)
    }

    /// Acquires a typed operation resource with `SharedRead` or `ExclusiveWrite` (FR-016 / FR-017).
    pub fn acquire_resource(
        &mut self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
    ) -> Result<LockGrant, CoreError> {
        self.check_agent_not_paused_or_stopped(agent_id)?;
        self.check_process_scope(agent_id, &resource, lock_mode)?;
        self.touch_agent(agent_id);
        let res = self.resources.acquire(
            agent_id,
            resource.clone(),
            lock_mode,
            self.mode,
            Self::now_ms(),
        );
        match res {
            Ok(grant) => {
                if let ResourceKind::Window { window_id } = &resource {
                    if lock_mode == LockMode::ExclusiveWrite {
                        self.window_owners
                            .insert(*window_id, agent_id.to_string());
                    }
                }
                self.push_event(EngineEvent::ResourceAcquired {
                    agent_id: agent_id.to_string(),
                    resource,
                    lock_mode,
                });
                Ok(grant)
            }
            Err(err) => {
                if matches!(err, CoreError::ModeViolation { .. }) {
                    self.push_event(EngineEvent::SecurityDenied {
                        agent_id: agent_id.to_string(),
                        operation: format!("acquire_resource({})", resource.canonical()),
                        reason: err.to_string(),
                    });
                }
                Err(err)
            }
        }
    }

    /// Registers a wait edge for cycle detection before waiting on a locked resource.
    pub fn register_resource_wait(
        &mut self,
        agent_id: &str,
        resource: &ResourceKind,
    ) -> Result<(), CoreError> {
        self.resources.register_wait(agent_id, resource)
    }

    pub fn clear_resource_wait(&mut self, agent_id: &str) {
        self.resources.clear_wait(agent_id);
    }

    /// Releases a specific typed resource held by `agent_id`.
    pub fn release_resource(&mut self, agent_id: &str, resource: &ResourceKind) -> bool {
        let released = self.resources.release(agent_id, resource);
        if released {
            if let ResourceKind::Window { window_id } = resource {
                if self.window_owners.get(window_id).map(String::as_str) == Some(agent_id) {
                    self.window_owners.remove(window_id);
                    self.focus_checks.remove(window_id);
                    self.snapshots.retain(|_, s| s.window_id != *window_id);
                }
            }
            self.push_event(EngineEvent::ResourceReleased {
                agent_id: agent_id.to_string(),
                resource: resource.clone(),
                reason: "explicit_release".into(),
            });
        }
        released
    }

    pub fn list_locks(&self) -> Vec<LockGrant> {
        self.resources.snapshot()
    }

    /// Assigns exclusive operational ownership of a window to `agent_id` (FR-014 / FR-017).
    pub fn acquire_window(
        &mut self,
        agent_id: &str,
        window: &WindowInfo,
        cursor_id: Option<&str>,
    ) -> Result<(), CoreError> {
        self.acquire_window_opts(agent_id, window, cursor_id, false)
    }

    /// Assigns exclusive operational ownership of a window, optionally also locking `Process { pid }`
    /// to prevent process-level shared-state conflicts across sibling windows (FR-016).
    pub fn acquire_window_opts(
        &mut self,
        agent_id: &str,
        window: &WindowInfo,
        cursor_id: Option<&str>,
        lock_process: bool,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        self.touch_agent(agent_id);
        if let Some(rec) = self.human_preemption.pause_record(agent_id) {
            return Err(CoreError::PausedByHuman {
                agent_id: agent_id.to_string(),
                window_id: rec.window_id,
                policy: rec.policy.to_string(),
            });
        }
        if self.paused_agents.contains(agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "paused".into(),
            });
        }

        if let Some(cid) = cursor_id {
            let cursor = self.get_cursor_checked(cid, agent_id)?;
            if cursor.target_window != Some(window.window_id)
                && (!cursor.held_keys.is_empty() || !cursor.buttons.pressed_buttons().is_empty())
            {
                return Err(CoreError::TargetMismatch);
            }
            if !cursor.permissions.allows_app(&window.app_name) {
                self.push_event(EngineEvent::SecurityDenied {
                    agent_id: agent_id.to_string(),
                    operation: "acquire_window".into(),
                    reason: format!("application '{}' is not permitted", window.app_name),
                });
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.to_string(),
                    operation: "acquire_window".into(),
                    reason: format!("application '{}' is not permitted", window.app_name),
                });
            }
            if !cursor.permissions.allows_window(window.window_id) {
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.to_string(),
                    operation: "acquire_window".into(),
                    reason: format!("window {} is not in allowlist", window.window_id),
                });
            }
        }

        // Check process-level exclusive conflict if another agent locked this PID.
        if let Some(holder) = self
            .resources
            .conflicting_process_holder(agent_id, window.pid)
        {
            return Err(CoreError::ResourceLocked {
                resource: ResourceKind::Process { pid: window.pid }.canonical(),
                holders: holder,
                requested_mode: "window_acquire".into(),
            });
        }

        if let Some(existing_owner) = self.window_owners.get(&window.window_id) {
            if existing_owner != agent_id {
                return Err(CoreError::WindowAlreadyOwned {
                    window_id: window.window_id,
                    owner: existing_owner.clone(),
                });
            }
        }

        let win_res = ResourceKind::Window {
            window_id: window.window_id,
        };
        // Preflight the second grant before upgrading or replacing an existing window lock.
        if lock_process {
            self.check_resource(
                agent_id,
                &ResourceKind::Process { pid: window.pid },
                LockMode::ExclusiveWrite,
            )?;
        }
        let now = Self::now_ms();
        self.resources
            .acquire(agent_id, win_res.clone(), LockMode::ExclusiveWrite, self.mode, now)?;
        if lock_process {
            let proc_res = ResourceKind::Process { pid: window.pid };
            if let Err(err) = self.resources.acquire(
                agent_id,
                proc_res.clone(),
                LockMode::ExclusiveWrite,
                self.mode,
                now,
            ) {
                let _ = self.resources.release(agent_id, &win_res);
                return Err(err);
            }
            self.push_event(EngineEvent::ResourceAcquired {
                agent_id: agent_id.to_string(),
                resource: proc_res,
                lock_mode: LockMode::ExclusiveWrite,
            });
        }

        let newly_owned = !self.window_owners.contains_key(&window.window_id);
        self.window_owners
            .insert(window.window_id, agent_id.to_string());
        if newly_owned {
            self.push_event(EngineEvent::WindowAcquired {
                window_id: window.window_id,
                agent_id: agent_id.to_string(),
            });
            self.push_event(EngineEvent::ResourceAcquired {
                agent_id: agent_id.to_string(),
                resource: win_res,
                lock_mode: LockMode::ExclusiveWrite,
            });
        }

        if let Some(cid) = cursor_id {
            if let Some(cursor) = self.cursors.get_mut(cid) {
                cursor.target_window = Some(window.window_id);
            }
        }
        Ok(())
    }

    /// Inherits operational ownership for a non-elevated dialog owned by an acquired parent window (FR-015).
    ///
    /// Strictly refuses elevated dialogs, system dialogs, or unowned dialogs.
    pub fn inherit_dialog(
        &mut self,
        agent_id: &str,
        parent_window_id: WindowId,
        dialog: &DialogInfo,
        dialog_window_info: &WindowInfo,
        cursor_id: Option<&str>,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        if self.owner_of(parent_window_id) != Some(agent_id) {
            return Err(CoreError::WindowNotAcquired {
                window_id: parent_window_id,
                agent_id: agent_id.to_string(),
            });
        }
        if let Err(err) = validate_dialog_inheritance(self.dialog_policy, parent_window_id, dialog)
            .and_then(|()| dialog.validate_live_target(parent_window_id, dialog_window_info))
        {
            self.push_event(EngineEvent::SecurityDenied {
                agent_id: agent_id.to_string(),
                operation: "inherit_dialog".into(),
                reason: err.to_string(),
            });
            return Err(err);
        }
        self.acquire_window(agent_id, dialog_window_info, cursor_id)?;
        self.push_event(EngineEvent::WindowStateChanged {
            window_id: dialog.window_id,
            change: format!("dialog_inherited_from:{parent_window_id}"),
        });
        Ok(())
    }

    /// Releases window ownership held by `agent_id`.
    pub fn release_window(
        &mut self,
        agent_id: &str,
        window_id: WindowId,
    ) -> Result<(), CoreError> {
        match self.window_owners.get(&window_id) {
            Some(owner) if owner == agent_id => {
                self.window_owners.remove(&window_id);
                self.focus_checks.remove(&window_id);
                self.snapshots.retain(|_, s| s.window_id != window_id);
                let win_res = ResourceKind::Window { window_id };
                let _ = self.resources.release(agent_id, &win_res);
                for cursor in self.cursors.values_mut() {
                    if cursor.agent_id == agent_id && cursor.target_window == Some(window_id) {
                        cursor.target_window = None;
                    }
                }
                self.push_event(EngineEvent::WindowReleased {
                    window_id,
                    agent_id: agent_id.to_string(),
                });
                self.push_event(EngineEvent::ResourceReleased {
                    agent_id: agent_id.to_string(),
                    resource: win_res,
                    reason: "release_window".into(),
                });
                Ok(())
            }
            Some(owner) => Err(CoreError::WindowAlreadyOwned {
                window_id,
                owner: owner.clone(),
            }),
            None => Err(CoreError::WindowNotAcquired {
                window_id,
                agent_id: agent_id.to_string(),
            }),
        }
    }

    /// Validate the proposed cursor and permissions before changing an existing task or grant.
    pub fn check_assignment_cursor(
        &self,
        agent_id: &str,
        window: &WindowInfo,
        permissions: Option<&AgentPermissions>,
        auto_create_cursor: bool,
    ) -> Result<Option<String>, CoreError> {
        self.check_agent_not_paused_or_stopped(agent_id)?;
        self.check_process_scope(
            agent_id,
            &ResourceKind::Window {
                window_id: window.window_id,
            },
            LockMode::ExclusiveWrite,
        )?;
        let cursor = self.cursors.values().find(|c| {
            c.agent_id == agent_id
                && c.held_keys.is_empty()
                && c.buttons.pressed_buttons().is_empty()
        });
        if cursor.is_none() && !auto_create_cursor {
            return Err(CoreError::CursorNotFound {
                cursor_id: format!("no cursor registered for agent '{agent_id}'"),
            });
        }
        let permits = |p: &AgentPermissions| {
            p.allows_app(&window.app_name) && p.allows_window(window.window_id)
        };
        if !permissions
            .or_else(|| cursor.map(|c| &c.permissions))
            .map_or_else(|| permits(&AgentPermissions::default()), permits)
        {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.into(),
                operation: "assign_window".into(),
                reason: "Target not permitted / この対象への割り当ては許可されていません".into(),
            });
        }
        Ok(cursor.map(|c| c.cursor_id.clone()))
    }

    /// GM/coordinator window assignment (Phase 3): binds a window exclusively to `agent_id`,
    /// sets task & optional character branding, and auto-creates a cursor if requested.
    #[allow(clippy::too_many_arguments)]
    pub fn assign_window(
        &mut self,
        agent_id: &str,
        window: &WindowInfo,
        task_id: Option<String>,
        permissions: Option<AgentPermissions>,
        character: Option<CharacterProfile>,
        color: Option<CursorColor>,
        auto_create_cursor: bool,
    ) -> Result<VirtualCursor, CoreError> {
        let existing_cid = self.check_assignment_cursor(
            agent_id,
            window,
            permissions.as_ref(),
            auto_create_cursor,
        )?;
        // Only change the cursor profile after the lock has been granted.
        self.acquire_window(agent_id, window, None)?;

        let cursor_id = match existing_cid {
            Some(cid) => {
                if let Some(cur) = self.cursors.get_mut(&cid) {
                    if let Some(perms) = permissions {
                        cur.permissions = perms;
                    }
                    if task_id.is_some() {
                        cur.task_id = task_id.clone();
                    }
                    if let Some(ref prof) = character {
                        cur.apply_character_profile(prof);
                    }
                    if let Some(c) = color {
                        cur.color = c;
                    }
                }
                cid
            }
            None => {
                let c = self.create_cursor_with_profile(
                    agent_id,
                    color,
                    permissions,
                    task_id.clone(),
                    character,
                    Some(0),
                )?;
                c.cursor_id
            }
        };

        if let Some(cur) = self.cursors.get_mut(&cursor_id) {
            cur.target_window = Some(window.window_id);
            cur.position = window_center_point(window);
            cur.visible = true;
        }
        self.push_event(EngineEvent::WindowAssigned {
            window_id: window.window_id,
            agent_id: agent_id.to_string(),
            task_id,
        });
        Ok(self.cursors.get(&cursor_id).unwrap().clone())
    }

    /// Revokes GM window assignment and releases locks/ownership (Phase 3).
    pub fn unassign_window(
        &mut self,
        agent_id: &str,
        window_id: WindowId,
    ) -> Result<Vec<HeldInputRelease>, CoreError> {
        match self.window_owners.get(&window_id) {
            Some(owner) if owner == agent_id => {}
            Some(owner) => {
                return Err(CoreError::WindowAlreadyOwned {
                    window_id,
                    owner: owner.clone(),
                });
            }
            None => {
                return Err(CoreError::WindowNotAcquired {
                    window_id,
                    agent_id: agent_id.to_string(),
                });
            }
        }
        let mut releases = Vec::new();
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == agent_id && cursor.target_window == Some(window_id) {
                let pressed = cursor.buttons.pressed_buttons();
                let keys = std::mem::take(&mut cursor.held_keys);
                let had_drag = cursor.dragging.take().is_some();
                cursor.buttons.clear();
                cursor.visible = false;
                if !pressed.is_empty() || !keys.is_empty() || had_drag {
                    releases.push(HeldInputRelease {
                        cursor_id: cursor.cursor_id.clone(),
                        agent_id: cursor.agent_id.clone(),
                        target_window: Some(window_id),
                        position: cursor.position,
                        pressed_buttons: pressed,
                        held_keys: keys,
                    });
                }
            }
        }
        self.release_window(agent_id, window_id)?;
        self.push_event(EngineEvent::WindowUnassigned {
            window_id,
            agent_id: agent_id.to_string(),
        });
        Ok(releases)
    }

    /// Atomically transfers window ownership, exclusive lock, and cursor/task context
    /// from `from_agent_id` to `to_agent_id` with zero window-steal gap (Phase 3).
    #[allow(clippy::too_many_arguments)]
    pub fn handoff_window(
        &mut self,
        from_agent_id: &str,
        to_agent_id: &str,
        window: &WindowInfo,
        to_task_id: Option<String>,
        to_character: Option<CharacterProfile>,
        to_color: Option<CursorColor>,
        note: Option<String>,
    ) -> Result<(HandoffOutcome, Vec<HeldInputRelease>), CoreError> {
        self.ensure_not_stopped()?;
        if from_agent_id == to_agent_id {
            return Err(CoreError::PermissionDenied {
                agent_id: from_agent_id.to_string(),
                operation: "handoff_window".into(),
                reason: "cannot handoff window to the same agent".into(),
            });
        }
        if self.owner_of(window.window_id) != Some(from_agent_id) {
            return Err(CoreError::WindowNotAcquired {
                window_id: window.window_id,
                agent_id: from_agent_id.to_string(),
            });
        }
        if self.paused_agents.contains(to_agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: to_agent_id.to_string(),
                state: "paused".into(),
            });
        }
        if let Some(rec) = self.human_preemption.pause_record(to_agent_id) {
            return Err(CoreError::PausedByHuman {
                agent_id: to_agent_id.to_string(),
                window_id: rec.window_id,
                policy: rec.policy.to_string(),
            });
        }

        let recipient = self.check_assignment_cursor(to_agent_id, window, None, true)?;
        // 1. Collect & clear any held buttons/keys/drags on from_agent's cursors targeting this window.
        let mut releases = Vec::new();
        let mut last_pos = window_center_point(window);
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == from_agent_id && cursor.target_window == Some(window.window_id) {
                if point_in_window_bounds(cursor.position, window) {
                    last_pos = cursor.position;
                }
                let pressed = cursor.buttons.pressed_buttons();
                let keys = std::mem::take(&mut cursor.held_keys);
                let had_drag = cursor.dragging.take().is_some();
                cursor.buttons.clear();
                cursor.target_window = None;
                cursor.visible = false;
                cursor.status = CursorStatus::Idle;
                cursor.activity_label = format!("Handed off -> {to_agent_id}");
                if !pressed.is_empty() || !keys.is_empty() || had_drag {
                    releases.push(HeldInputRelease {
                        cursor_id: cursor.cursor_id.clone(),
                        agent_id: cursor.agent_id.clone(),
                        target_window: Some(window.window_id),
                        position: cursor.position,
                        pressed_buttons: pressed,
                        held_keys: keys,
                    });
                }
            }
        }

        // 2. Ensure target agent has a cursor (reuse existing or auto-create).
        let to_cursor_id = match recipient {
            Some(cid) => {
                if let Some(cur) = self.cursors.get_mut(&cid) {
                    if to_task_id.is_some() {
                        cur.task_id = to_task_id.clone();
                    }
                    if let Some(ref prof) = to_character {
                        cur.apply_character_profile(prof);
                    }
                    if let Some(c) = to_color {
                        cur.color = c;
                    }
                    cur.target_window = Some(window.window_id);
                    cur.position = last_pos;
                    cur.visible = true;
                    cur.activity_label = note
                        .clone()
                        .unwrap_or_else(|| format!("Received from {from_agent_id}"));
                }
                cid
            }
            None => {
                let c = self.create_cursor_with_profile(
                    to_agent_id,
                    to_color,
                    None,
                    to_task_id.clone(),
                    to_character,
                    Some(0),
                )?;
                if let Some(cur) = self.cursors.get_mut(&c.cursor_id) {
                    cur.target_window = Some(window.window_id);
                    cur.position = last_pos;
                    cur.visible = true;
                    cur.activity_label = note
                        .clone()
                        .unwrap_or_else(|| format!("Received from {from_agent_id}"));
                }
                c.cursor_id
            }
        };

        // 3. Atomically swap exclusive window lock + ownership in-place (zero gap!).
        let win_res = ResourceKind::Window {
            window_id: window.window_id,
        };
        let _ = self.resources.release(from_agent_id, &win_res);
        self.resources.acquire(
            to_agent_id,
            win_res.clone(),
            LockMode::ExclusiveWrite,
            self.mode,
            Self::now_ms(),
        )?;
        self.window_owners
            .insert(window.window_id, to_agent_id.to_string());
        if self.focus_checks.contains(&window.window_id) {
            self.interrupt(from_agent_id);
            self.interrupt(to_agent_id);
        }
        self.snapshots
            .retain(|_, s| s.window_id != window.window_id);
        self.touch_agent(to_agent_id);

        self.push_event(EngineEvent::ResourceReleased {
            agent_id: from_agent_id.to_string(),
            resource: win_res.clone(),
            reason: format!("handoff_to:{to_agent_id}"),
        });
        self.push_event(EngineEvent::ResourceAcquired {
            agent_id: to_agent_id.to_string(),
            resource: win_res,
            lock_mode: LockMode::ExclusiveWrite,
        });
        self.push_event(EngineEvent::WindowHandoff {
            window_id: window.window_id,
            from_agent_id: from_agent_id.to_string(),
            to_agent_id: to_agent_id.to_string(),
            to_task_id: to_task_id.clone(),
            note: note.clone(),
        });

        let outcome = HandoffOutcome {
            canonical_window_id: window.window_id.canonical(),
            window_id: window.window_id,
            from_agent_id: from_agent_id.to_string(),
            to_agent_id: to_agent_id.to_string(),
            to_task_id,
            to_cursor_id,
            released_held_inputs: releases.len(),
            note,
            kernel_mode: self.kernel_mode,
        };
        Ok((outcome, releases))
    }

    /// Updates GUI task progress (`0..=100`), `task_id`, and `activity_label` on an agent's cursor (Phase 3).
    pub fn update_task_progress(
        &mut self,
        agent_id: &str,
        cursor_id: Option<&str>,
        task_id: Option<String>,
        progress: Option<u8>,
        activity_label: Option<String>,
    ) -> Result<VirtualCursor, CoreError> {
        let cid = match cursor_id {
            Some(c) => {
                let _ = self.get_cursor_checked(c, agent_id)?;
                c.to_string()
            }
            None => self
                .cursors
                .values()
                .find(|c| c.agent_id == agent_id)
                .map(|c| c.cursor_id.clone())
                .ok_or_else(|| CoreError::CursorNotFound {
                    cursor_id: format!("no cursor for agent '{agent_id}'"),
                })?,
        };

        let clamped = progress.map(|p| p.min(100));
        let updated = {
            let cur = self.cursors.get_mut(&cid).unwrap();
            if task_id.is_some() {
                cur.task_id = task_id;
            }
            if clamped.is_some() {
                cur.task_progress = clamped;
            }
            if let Some(lbl) = activity_label {
                cur.activity_label = lbl;
            }
            cur.clone()
        };

        self.push_event(EngineEvent::TaskProgressUpdated {
            agent_id: agent_id.to_string(),
            cursor_id: cid,
            task_id: updated.task_id.clone(),
            progress: updated.task_progress,
            activity_label: updated.activity_label.clone(),
        });
        Ok(updated)
    }

    pub fn owner_of(&self, window_id: WindowId) -> Option<&str> {
        self.window_owners.get(&window_id).map(String::as_str)
    }

    pub fn acquired_windows(&self) -> Vec<(String, WindowId)> {
        self.window_owners
            .iter()
            .map(|(wid, owner)| (owner.clone(), *wid))
            .collect()
    }

    pub fn has_human_paused_agents(&self) -> bool {
        !self.human_preemption.all_paused().is_empty()
    }

    /// Returns true if `agent_id` is neither emergency-stopped, paused, human-paused, nor stopped.
    pub fn is_agent_active_for_kernel(&self, agent_id: &str) -> bool {
        if self.emergency_stopped
            || self.paused_agents.contains(agent_id)
            || self.human_preemption.pause_record(agent_id).is_some()
        {
            return false;
        }
        !self
            .cursors
            .values()
            .any(|c| c.agent_id == agent_id && c.status == CursorStatus::Stopped)
    }

    /// A resume permits a new action. It must never resume an interrupted send.
    pub fn interruption_generation(&self, agent_id: &str) -> (u64, u64) {
        (
            self.stop_generation,
            self.interruptions.get(agent_id).copied().unwrap_or(0),
        )
    }

    fn interrupt(&mut self, agent_id: &str) {
        let n = self.interruptions.entry(agent_id.into()).or_default();
        *n = n.wrapping_add(1);
    }

    /// Expire queued sends without changing the manual or human pause state.
    pub fn require_focus_check(&mut self, agent: &str, id: WindowId) -> Vec<HeldInputRelease> {
        if self.owner_of(id) != Some(agent) {
            return Vec::new();
        }
        self.interrupt(agent);
        self.focus_checks.insert(id);
        self.snapshots.retain(|_, s| s.window_id != id);
        self.human_preemption.require_explicit_resume(agent);
        self.take_held_inputs(agent, None)
    }

    pub fn needs_focus_check(&self, id: WindowId) -> bool {
        self.focus_checks.contains(&id)
    }

    pub fn complete_focus_check(&mut self, agent: &str, id: WindowId) {
        if self.owner_of(id) == Some(agent) && self.focus_checks.remove(&id) {
            // Requests queued during the recovery must not follow the first new step.
            self.interrupt(agent);
        }
    }

    pub fn take_held_inputs(
        &mut self,
        agent_id: &str,
        window: Option<WindowId>,
    ) -> Vec<HeldInputRelease> {
        let mut releases = Vec::new();
        for cursor in self
            .cursors
            .values_mut()
            .filter(|c| c.agent_id == agent_id && (window.is_none() || c.target_window == window))
        {
            let pressed_buttons = cursor.buttons.pressed_buttons();
            let held_keys = std::mem::take(&mut cursor.held_keys);
            cursor.buttons.clear();
            cursor.dragging = None;
            if !pressed_buttons.is_empty() || !held_keys.is_empty() {
                releases.push(HeldInputRelease {
                    cursor_id: cursor.cursor_id.clone(),
                    agent_id: agent_id.into(),
                    target_window: cursor.target_window,
                    position: cursor.position,
                    pressed_buttons,
                    held_keys,
                });
            }
        }
        releases
    }

    /// Checks whether `agent_id` is currently allowed to continue an animated operation (slide/wait).
    pub fn check_agent_not_paused_or_stopped(&self, agent_id: &str) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        if let Some(rec) = self.human_preemption.pause_record(agent_id) {
            return Err(CoreError::PausedByHuman {
                agent_id: agent_id.to_string(),
                window_id: rec.window_id,
                policy: rec.policy.to_string(),
            });
        }
        if self.paused_agents.contains(agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "paused".into(),
            });
        }
        if self
            .cursors
            .values()
            .any(|c| c.agent_id == agent_id && c.status == CursorStatus::Stopped)
        {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "stopped".into(),
            });
        }
        Ok(())
    }

    /// Updates a virtual cursor's visual position during a smooth slide animation.
    pub fn set_cursor_slide_position(&mut self, cursor_id: &str, desktop_pos: PointI32) {
        if let Some(cur) = self.cursors.get_mut(cursor_id) {
            cur.position = desktop_pos;
            cur.visible = true;
            if cur.status == CursorStatus::Idle {
                cur.status = CursorStatus::Working;
            }
        }
    }

    /// Processes a non-blocking human activity sample against all AI-acquired windows (FR-018).
    pub fn process_human_sample(
        &mut self,
        sample: HumanActivitySample,
        live_targets: &[(String, AcquiredWindowTarget)],
    ) -> Vec<PreemptionTransition> {
        let mut transitions =
            self.human_preemption
                .evaluate_sample_with_mode(self.mode, sample, live_targets);
        for tr in &mut transitions {
            if let PreemptionTransition::PausedByHuman {
                agent_id, policy, ..
            } = tr
            {
                if self
                    .focus_checks
                    .iter()
                    .any(|id| self.owner_of(*id) == Some(agent_id))
                    && self.human_preemption.require_explicit_resume(agent_id)
                {
                    *policy = ResumePolicy::ExplicitResume;
                }
            }
        }

        for tr in &transitions {
            match tr {
                PreemptionTransition::PausedByHuman {
                    agent_id,
                    window_id,
                    policy,
                    reason,
                } => {
                    self.interrupt(agent_id);
                    for cursor in self.cursors.values_mut() {
                        if cursor.agent_id == *agent_id && cursor.status != CursorStatus::Stopped {
                            cursor.status = CursorStatus::PausedByHuman;
                            cursor.activity_label = "PAUSED (HUMAN)".into();
                        }
                    }
                    self.push_event(EngineEvent::HumanIntervention {
                        agent_id: agent_id.clone(),
                        window_id: *window_id,
                        policy: *policy,
                        reason: reason.clone(),
                    });
                    self.push_event(EngineEvent::AgentPaused {
                        agent_id: agent_id.clone(),
                        reason: format!("human_intervention:{policy}"),
                    });
                }
                PreemptionTransition::AutoResumed {
                    agent_id,
                    window_id,
                    idle_ms,
                } => {
                    for cursor in self.cursors.values_mut() {
                        if cursor.agent_id == *agent_id
                            && cursor.status == CursorStatus::PausedByHuman
                            && !self.paused_agents.contains(agent_id)
                            && !self.emergency_stopped
                        {
                            cursor.status = CursorStatus::Idle;
                            cursor.activity_label.clear();
                        }
                    }
                    self.push_event(EngineEvent::HumanAutoResumed {
                        agent_id: agent_id.clone(),
                        window_id: *window_id,
                        idle_ms: *idle_ms,
                    });
                    self.push_event(EngineEvent::AgentResumed {
                        agent_id: agent_id.clone(),
                    });
                }
                PreemptionTransition::AbortedByHuman {
                    agent_id,
                    window_id,
                } => {
                    self.interrupt(agent_id);
                    for cursor in self.cursors.values_mut() {
                        if cursor.agent_id == *agent_id {
                            cursor.status = CursorStatus::Stopped;
                            cursor.activity_label = "ABORTED (HUMAN)".into();
                        }
                    }
                    self.push_event(EngineEvent::HumanIntervention {
                        agent_id: agent_id.clone(),
                        window_id: *window_id,
                        policy: ResumePolicy::Abort,
                        reason: "aborted due to human intervention".into(),
                    });
                    self.push_event(EngineEvent::TaskStopped {
                        agent_id: agent_id.clone(),
                        reason: "aborted_by_human_policy".into(),
                    });
                }
            }
        }

        transitions
    }

    /// Cleans up ALL resources, windows, cursors, and held inputs for an agent on abnormal exit
    /// or MCP disconnect (FR-019).
    pub fn cleanup_agent(
        &mut self,
        agent_id: &str,
        reason: impl Into<String>,
    ) -> Vec<HeldInputRelease> {
        let reason = reason.into();
        self.interrupt(agent_id);
        self.paused_agents.remove(agent_id);
        self.human_preemption.clear_agent(agent_id);
        self.agent_last_seen_ms.remove(agent_id);

        // Release owned windows.
        let owned_wins: Vec<WindowId> = self
            .window_owners
            .iter()
            .filter(|(_, owner)| owner.as_str() == agent_id)
            .map(|(wid, _)| *wid)
            .collect();
        for wid in owned_wins {
            self.window_owners.remove(&wid);
            self.focus_checks.remove(&wid);
            self.snapshots.retain(|_, s| s.window_id != wid);
            self.push_event(EngineEvent::WindowReleased {
                window_id: wid,
                agent_id: agent_id.to_string(),
            });
        }

        // Release all typed locks held by this agent.
        let released_locks = self.resources.release_all_for_agent(agent_id);
        for res in released_locks {
            self.push_event(EngineEvent::ResourceReleased {
                agent_id: agent_id.to_string(),
                resource: res,
                reason: reason.clone(),
            });
        }

        // Destroy all cursors belonging to this agent and collect held button/key releases.
        let cids: Vec<String> = self
            .cursors
            .values()
            .filter(|c| c.agent_id == agent_id)
            .map(|c| c.cursor_id.clone())
            .collect();
        let mut releases = Vec::new();
        for cid in cids {
            if let Some(mut cursor) = self.cursors.remove(&cid) {
                let pressed = cursor.buttons.pressed_buttons();
                let keys = std::mem::take(&mut cursor.held_keys);
                let had_drag = cursor.dragging.take().is_some();
                if !pressed.is_empty() || !keys.is_empty() || had_drag {
                    releases.push(HeldInputRelease {
                        cursor_id: cursor.cursor_id.clone(),
                        agent_id: cursor.agent_id.clone(),
                        target_window: cursor.target_window,
                        position: cursor.position,
                        pressed_buttons: pressed,
                        held_keys: keys,
                    });
                }
                self.push_event(EngineEvent::CursorDestroyed {
                    cursor_id: cursor.cursor_id,
                    agent_id: cursor.agent_id,
                });
            }
        }

        self.push_event(EngineEvent::TaskStopped {
            agent_id: agent_id.to_string(),
            reason,
        });
        releases
    }

    /// Cleans up locks, ownership, and held drag/button states when a target window closes mid-operation (FR-019).
    pub fn cleanup_closed_window(&mut self, window_id: WindowId) -> Vec<HeldInputRelease> {
        self.focus_checks.remove(&window_id);
        self.snapshots.retain(|_, s| s.window_id != window_id);
        let mut releases = Vec::new();
        if let Some(owner) = self.window_owners.remove(&window_id) {
            self.push_event(EngineEvent::WindowReleased {
                window_id,
                agent_id: owner,
            });
        }

        let removed_locks = self.resources.release_all_for_window(window_id);
        for (res, holders) in removed_locks {
            for h in holders {
                self.push_event(EngineEvent::ResourceReleased {
                    agent_id: h,
                    resource: res.clone(),
                    reason: "target_window_closed".into(),
                });
            }
        }

        for cursor in self.cursors.values_mut() {
            if cursor.target_window == Some(window_id) {
                cursor.target_window = None;
                let pressed = cursor.buttons.pressed_buttons();
                let keys = std::mem::take(&mut cursor.held_keys);
                let had_drag = cursor.dragging.take().is_some();
                cursor.buttons.clear();
                cursor.status = CursorStatus::Idle;
                cursor.activity_label = "TARGET CLOSED".into();
                if !pressed.is_empty() || !keys.is_empty() || had_drag {
                    releases.push(HeldInputRelease {
                        cursor_id: cursor.cursor_id.clone(),
                        agent_id: cursor.agent_id.clone(),
                        target_window: Some(window_id),
                        position: cursor.position,
                        pressed_buttons: pressed,
                        held_keys: keys,
                    });
                }
            }
        }

        self.push_event(EngineEvent::WindowStateChanged {
            window_id,
            change: "closed".into(),
        });
        releases
    }

    /// Expires idle agents whose lease exceeded `lease_timeout_ms` (FR-019).
    pub fn expire_stale_agents(
        &mut self,
        now_ms: u64,
        lease_timeout_ms: u64,
    ) -> Vec<(String, Vec<HeldInputRelease>)> {
        let expired: Vec<String> = self
            .agent_last_seen_ms
            .iter()
            .filter(|(_, &last)| now_ms.saturating_sub(last) > lease_timeout_ms)
            .map(|(a, _)| a.clone())
            .collect();
        let mut out = Vec::new();
        for agent_id in expired {
            let rels = self.cleanup_agent(&agent_id, "agent_lease_expired");
            out.push((agent_id, rels));
        }
        out
    }

    /// Registers a captured screenshot's metadata and assigns a monotonic generation (FR-010).
    pub fn register_snapshot(&mut self, mut meta: SnapshotMeta) -> SnapshotMeta {
        self.next_snapshot_gen += 1;
        meta.generation = self.next_snapshot_gen;
        if meta.snapshot_id.is_empty() {
            meta.snapshot_id = format!("snap-{}", meta.generation);
        }
        self.snapshots.insert(meta.snapshot_id.clone(), meta.clone());
        if self.snapshots.len() > 256 {
            let min_gen = self.next_snapshot_gen.saturating_sub(200);
            self.snapshots.retain(|_, v| v.generation >= min_gen);
        }
        meta
    }

    pub fn get_snapshot(&self, snapshot_id: &str) -> Option<&SnapshotMeta> {
        self.snapshots.get(snapshot_id)
    }

    pub fn validate_snapshot(
        &self,
        snapshot_id: &str,
        live_window: &WindowInfo,
        max_age_ms: Option<u64>,
    ) -> Result<&SnapshotMeta, CoreError> {
        let meta = self
            .snapshots
            .get(snapshot_id)
            .ok_or_else(|| CoreError::SnapshotNotFound {
                snapshot_id: snapshot_id.to_string(),
            })?;
        SnapshotValidator::validate(meta, live_window, Some(Self::now_ms()), max_age_ms)?;
        Ok(meta)
    }

    /// Central authorization gate invoked before ANY GUI mutation (FR-007 / FR-014 / FR-018 / FR-024 / FR-027).
    pub fn authorize_action(
        &mut self,
        agent_id: &str,
        cursor_id: &str,
        live_window: &WindowInfo,
        action: &InputAction,
        snapshot_id: Option<&str>,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        self.touch_agent(agent_id);

        if let Some(rec) = self.human_preemption.pause_record(agent_id) {
            return Err(CoreError::PausedByHuman {
                agent_id: agent_id.to_string(),
                window_id: rec.window_id,
                policy: rec.policy.to_string(),
            });
        }

        if self.paused_agents.contains(agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "paused".into(),
            });
        }

        let cursor = self.get_cursor_checked(cursor_id, agent_id)?.clone();
        if matches!(
            cursor.status,
            CursorStatus::Paused | CursorStatus::PausedByHuman | CursorStatus::Stopped
        ) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: format!("{:?}", cursor.status).to_lowercase(),
            });
        }

        // Enforce window acquisition (FR-014).
        match self.window_owners.get(&live_window.window_id) {
            Some(owner) if owner == agent_id => {}
            _ => {
                self.push_event(EngineEvent::SecurityDenied {
                    agent_id: agent_id.to_string(),
                    operation: action.name().to_string(),
                    reason: "window not acquired".into(),
                });
                return Err(CoreError::WindowNotAcquired {
                    window_id: live_window.window_id,
                    agent_id: agent_id.to_string(),
                });
            }
        }

        if cursor.target_window != Some(live_window.window_id)
            && (!cursor.held_keys.is_empty() || !cursor.buttons.pressed_buttons().is_empty())
        {
            return Err(CoreError::TargetMismatch);
        }
        action.validate_client_points(live_window)?;
        if let InputAction::PressKey { modifiers, .. } = action {
            if modifiers.len() > 8
                || modifiers.iter().any(|key| {
                    !matches!(
                        key.trim().to_ascii_lowercase().as_str(),
                        "alt"
                            | "menu"
                            | "option"
                            | "shift"
                            | "ctrl"
                            | "control"
                            | "meta"
                            | "super"
                            | "win"
                            | "cmd"
                            | "command"
                    )
                })
            {
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.into(),
                    operation: action.name().into(),
                    reason:
                        "Unknown modifier. No keys sent. / 修飾キーを確認できず入力しませんでした。"
                            .into(),
                });
            }
        }
        if action
            .clipboard_op(&cursor.held_keys)
            .is_some_and(|op| !cursor.permissions.allows_op(op))
        {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.to_string(),
                operation: action.name().to_string(),
                reason: "Clipboard shortcut blocked / クリップボード操作を拒否しました".into(),
            });
        }

        // Enforce app & window permissions (FR-024).
        if !cursor.permissions.allows_app(&live_window.app_name) {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.to_string(),
                operation: action.name().to_string(),
                reason: format!("application '{}' is denied", live_window.app_name),
            });
        }
        if !cursor.permissions.allows_window(live_window.window_id) {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.to_string(),
                operation: action.name().to_string(),
                reason: "window not permitted".into(),
            });
        }
        let op = action.required_op();
        if !cursor.permissions.allows_op(op) {
            self.push_event(EngineEvent::PermissionRequested {
                agent_id: agent_id.to_string(),
                operation: action.name().to_string(),
                reason: format!("operation {op:?} is not granted"),
            });
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.to_string(),
                operation: action.name().to_string(),
                reason: format!("operation {op:?} is not granted"),
            });
        }

        // Enforce mode constraint on physical input (FR-007).
        if op == AllowedOp::PhysicalInput && !self.mode.allows_shared_physical_input() {
            return Err(CoreError::ModeViolation {
                mode: self.mode,
                operation: action.name().to_string(),
                reason: "shared physical input is prohibited in this mode".into(),
            });
        }

        // Enforce stale snapshot check if the caller provided a snapshot_id (FR-010).
        if let Some(sid) = snapshot_id {
            self.validate_snapshot(sid, live_window, None)?;
        }

        Ok(())
    }

    /// Authorizes read-only capture (screenshot / UI tree).
    pub fn authorize_observation(
        &self,
        agent_id: &str,
        cursor_id: Option<&str>,
        live_window: Option<&WindowInfo>,
        op: AllowedOp,
        is_desktop_or_monitor: bool,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        if cursor_id.is_none() {
            // Omitting a cursor must never expand an existing agent's permissions.
            let mut owned = self
                .cursors
                .values()
                .filter(|c| c.agent_id == agent_id)
                .peekable();
            if owned.peek().is_none() {
                let defaults = AgentPermissions::default();
                if is_desktop_or_monitor
                    || live_window.is_some_and(|w| !defaults.allows_app(&w.app_name))
                {
                    return Err(CoreError::PermissionDenied {
                        agent_id: agent_id.into(),
                        operation: format!("{op:?}"),
                        reason: "Observation is not permitted / この対象の参照は許可されていません"
                            .into(),
                    });
                }
            }
            for c in owned {
                self.authorize_observation(
                    agent_id,
                    Some(&c.cursor_id),
                    live_window,
                    op,
                    is_desktop_or_monitor,
                )?;
            }
        }
        if let Some(cid) = cursor_id {
            let cursor = self.get_cursor_checked(cid, agent_id)?;
            if !cursor.permissions.allows_op(op) {
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.to_string(),
                    operation: format!("{op:?}"),
                    reason: "observation op not permitted".into(),
                });
            }
            if is_desktop_or_monitor && !cursor.permissions.allow_capture_desktop {
                return Err(CoreError::PermissionDenied {
                    agent_id: agent_id.to_string(),
                    operation: format!("{op:?}"),
                    reason: "desktop/monitor capture is disabled for this agent".into(),
                });
            }
            if let Some(win) = live_window {
                if !cursor.permissions.allows_app(&win.app_name)
                    || !cursor.permissions.allows_window(win.window_id)
                {
                    return Err(CoreError::PermissionDenied {
                        agent_id: agent_id.to_string(),
                        operation: format!("{op:?}"),
                        reason: format!("application '{}' is denied", win.app_name),
                    });
                }
            }
        }
        Ok(())
    }

    /// Updates virtual cursor state after a mouse/key operation.
    pub fn apply_cursor_update(
        &mut self,
        cursor_id: &str,
        desktop_pos: Option<PointI32>,
        action: &InputAction,
        activity_label: impl Into<String>,
    ) {
        let now = Self::now_ms();
        let Some(cursor) = self.cursors.get_mut(cursor_id) else {
            return;
        };
        if let Some(pos) = desktop_pos {
            cursor.position = pos;
        }
        cursor.activity_label = activity_label.into();
        if cursor.status == CursorStatus::Idle {
            cursor.status = CursorStatus::Working;
        }
        match action {
            InputAction::Click { .. } | InputAction::DoubleClick { .. } => {
                cursor.last_click_ms = Some(now);
                cursor.last_click_pos = Some(cursor.position);
            }
            InputAction::MouseDown { button, .. } => {
                cursor.buttons.set(*button, true);
            }
            InputAction::MouseUp { button, .. } => {
                cursor.buttons.set(*button, false);
                cursor.dragging = None;
            }
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                ..
            } => {
                let end = desktop_pos.unwrap_or(PointI32::new(*to_x, *to_y));
                let origin = PointI32::new(
                    end.x - (*to_x - *from_x),
                    end.y - (*to_y - *from_y),
                );
                cursor.dragging = Some(DragState {
                    active: false,
                    button: *button,
                    origin,
                    current: end,
                    path: vec![origin, end],
                });
                cursor.last_click_ms = Some(now);
                cursor.last_click_pos = Some(end);
            }
            InputAction::Scroll {
                delta_x, delta_y, ..
            } => {
                cursor.scroll.delta_x = *delta_x;
                cursor.scroll.delta_y = *delta_y;
                cursor.scroll.last_updated_ms = now;
            }
            InputAction::KeyDown { key } => {
                if !cursor.held_keys.contains(key) {
                    cursor.held_keys.push(key.clone());
                }
            }
            InputAction::KeyUp { key } => {
                cursor.held_keys.retain(|k| k != key);
            }
            _ => {}
        }
    }

    pub fn pause_agent(&mut self, agent_id: &str) {
        self.interrupt(agent_id);
        self.paused_agents.insert(agent_id.to_string());
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == agent_id && cursor.status != CursorStatus::Stopped {
                cursor.status = CursorStatus::Paused;
            }
        }
        self.push_event(EngineEvent::AgentPaused {
            agent_id: agent_id.to_string(),
            reason: "manual_pause".into(),
        });
    }

    pub fn resume_agent(&mut self, agent_id: &str) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        self.paused_agents.remove(agent_id);
        self.human_preemption.clear_agent(agent_id);
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == agent_id
                && matches!(
                    cursor.status,
                    CursorStatus::Paused | CursorStatus::PausedByHuman
                )
            {
                cursor.status = CursorStatus::Idle;
                cursor.activity_label.clear();
            }
        }
        self.push_event(EngineEvent::AgentResumed {
            agent_id: agent_id.to_string(),
        });
        Ok(())
    }

    /// Latches global emergency stop (FR-027).
    pub fn trigger_emergency_stop(&mut self, reason: impl Into<String>) -> Vec<HeldInputRelease> {
        let reason = reason.into();
        self.emergency_stopped = true;
        self.stop_generation = self.stop_generation.wrapping_add(1);
        self.snapshots.clear();
        self.emergency_stop_reason = Some(reason.clone());
        let mut releases = Vec::new();
        for cursor in self.cursors.values_mut() {
            cursor.status = CursorStatus::Stopped;
            cursor.activity_label = "EMERGENCY STOPPED".into();
            let pressed = cursor.buttons.pressed_buttons();
            let keys = std::mem::take(&mut cursor.held_keys);
            if !pressed.is_empty() || !keys.is_empty() || cursor.dragging.is_some() {
                releases.push(HeldInputRelease {
                    cursor_id: cursor.cursor_id.clone(),
                    agent_id: cursor.agent_id.clone(),
                    target_window: cursor.target_window,
                    position: cursor.position,
                    pressed_buttons: pressed,
                    held_keys: keys,
                });
            }
            cursor.buttons.clear();
            cursor.dragging = None;
        }
        self.push_event(EngineEvent::EmergencyStopTriggered { reason });
        releases
    }

    /// Explicit reset of emergency stop (human-initiated).
    pub fn reset_emergency_stop(&mut self) {
        self.emergency_stopped = false;
        self.emergency_stop_reason = None;
        for cursor in self.cursors.values_mut() {
            if cursor.status == CursorStatus::Stopped {
                cursor.status = if self.human_preemption.pause_record(&cursor.agent_id).is_some() {
                    CursorStatus::PausedByHuman
                } else if self.paused_agents.contains(&cursor.agent_id) {
                    CursorStatus::Paused
                } else {
                    CursorStatus::Idle
                };
                cursor.activity_label.clear();
            }
        }
        self.push_event(EngineEvent::EmergencyStopReset);
    }

    /// Appends a structured audit entry to the bounded ring buffer, strictly redacting
    /// sensitive text or UIA password fields as `[REDACTED]` (FR-029 / FR-030).
    #[allow(clippy::too_many_arguments)]
    pub fn record_audit(
        &mut self,
        agent_id: impl Into<String>,
        task_id: Option<String>,
        target_window: Option<WindowId>,
        action: &InputAction,
        backend: Option<BackendKind>,
        verification: VerificationStatus,
        latency_ms: f64,
        is_password_field: bool,
        error: Option<String>,
    ) -> AuditEntry {
        let agent_id = agent_id.into();
        let detail = match action {
            InputAction::TypeText { text, sensitive } => {
                if *sensitive || is_password_field {
                    "[REDACTED]".to_string()
                } else {
                    format!("text_len={}", text.chars().count())
                }
            }
            InputAction::Click { x, y, button } => format!("{button:?}@({x},{y})"),
            InputAction::DoubleClick { x, y, button } => format!("dbl:{button:?}@({x},{y})"),
            InputAction::Move { x, y } => format!("({x},{y})"),
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                ..
            } => format!("{button:?}:({from_x},{from_y})->({to_x},{to_y})"),
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => format!("({x},{y}) dx={delta_x} dy={delta_y}"),
            InputAction::PressKey { key, modifiers } => format!("{modifiers:?}+{key}"),
            InputAction::KeyDown { key } => format!("down:{key}"),
            InputAction::KeyUp { key } => format!("up:{key}"),
            InputAction::MouseDown { x, y, button } => format!("down:{button:?}@({x},{y})"),
            InputAction::MouseUp { x, y, button } => format!("up:{button:?}@({x},{y})"),
            InputAction::InvokeElement {
                element_id,
                element_action,
            } => {
                if is_password_field {
                    format!("{element_id}:[REDACTED]")
                } else {
                    match element_action {
                        crate::backend::ElementAction::SetValue { value } => {
                            format!("{element_id}:set_value(len={})", value.chars().count())
                        }
                        other => format!("{element_id}:{other:?}"),
                    }
                }
            }
        };

        let is_redacted = match action {
            InputAction::TypeText { sensitive, .. } => *sensitive || is_password_field,
            InputAction::InvokeElement { .. } => is_password_field,
            _ => false,
        };
        // Failed, denied or ambiguous operations must not become executable replay entries.
        let action_payload = if backend.is_none()
            || is_redacted
            || error.is_some()
            || matches!(
                verification,
                VerificationStatus::Failed { .. } | VerificationStatus::Denied { .. }
            ) {
            None
        } else {
            Some(action.clone())
        };

        self.next_audit_seq += 1;
        let entry = AuditEntry {
            seq: self.next_audit_seq,
            timestamp_ms: Self::now_ms(),
            resource_locks: self.resources.locks_held_by(&agent_id),
            agent_id,
            task_id,
            target_window,
            action: action.name().to_string(),
            detail,
            backend,
            kernel_mode: self.kernel_mode,
            verification,
            latency_ms,
            error,
            action_payload,
        };
        if self.audit_log.len() >= MAX_AUDIT_RING {
            self.audit_log.pop_front();
        }
        self.audit_log.push_back(entry.clone());
        entry
    }

    pub fn audit_entries(&self, since_seq: Option<u64>, limit: usize) -> Vec<AuditEntry> {
        let min_seq = since_seq.unwrap_or(0);
        let list: Vec<AuditEntry> = self
            .audit_log
            .iter()
            .filter(|e| e.seq > min_seq)
            .cloned()
            .collect();
        if list.len() > limit {
            list[list.len() - limit..].to_vec()
        } else {
            list
        }
    }

    pub fn audit_log_len(&self) -> usize {
        self.audit_log.len()
    }

    pub fn events_since(&self, since_seq: Option<u64>, limit: usize) -> Vec<EventRecord> {
        let min_seq = since_seq.unwrap_or(0);
        let list: Vec<EventRecord> = self
            .events
            .iter()
            .filter(|e| e.seq > min_seq)
            .cloned()
            .collect();
        if list.len() > limit {
            list[list.len() - limit..].to_vec()
        } else {
            list
        }
    }

    pub fn drain_events(&mut self) -> Vec<EventRecord> {
        self.events.drain(..).collect()
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let mut owners: Vec<_> = self
            .window_owners
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        owners.sort_by_key(|(k, _)| k.canonical());
        let mut paused: Vec<_> = self.paused_agents.iter().cloned().collect();
        paused.sort();
        EngineSnapshot {
            mode: self.mode,
            kernel_mode: self.kernel_mode,
            emergency_stopped: self.emergency_stopped,
            emergency_stop_reason: self.emergency_stop_reason.clone(),
            cursors: self.cursors(),
            window_owners: owners,
            locks: self.resources.snapshot(),
            paused_agents: paused,
            human_paused_agents: self.human_preemption.all_paused(),
            dialog_inheritance: self.dialog_policy,
            audit_count: self.audit_log.len(),
            event_count: self.events.len(),
        }
    }

    fn ensure_not_stopped(&self) -> Result<(), CoreError> {
        if self.emergency_stopped {
            return Err(CoreError::EmergencyStopActive {
                reason: self
                    .emergency_stop_reason
                    .clone()
                    .unwrap_or_else(|| "stopped".into()),
            });
        }
        Ok(())
    }

    fn get_cursor_checked(
        &self,
        cursor_id: &str,
        agent_id: &str,
    ) -> Result<&VirtualCursor, CoreError> {
        let cursor = self
            .cursors
            .get(cursor_id)
            .ok_or_else(|| CoreError::CursorNotFound {
                cursor_id: cursor_id.to_string(),
            })?;
        if cursor.agent_id != agent_id {
            return Err(CoreError::CursorOwnerMismatch {
                cursor_id: cursor_id.to_string(),
                owner: cursor.agent_id.clone(),
                requester: agent_id.to_string(),
            });
        }
        Ok(cursor)
    }
}

fn window_center_point(window: &WindowInfo) -> PointI32 {
    let rect = if window.client_rect.width() > 0 && window.client_rect.height() > 0 {
        window.client_rect
    } else {
        window.window_rect
    };
    PointI32::new(rect.left + rect.width() / 2, rect.top + rect.height() / 2)
}

fn point_in_window_bounds(pt: PointI32, window: &WindowInfo) -> bool {
    let rect = if window.client_rect.width() > 0 && window.client_rect.height() > 0 {
        window.client_rect
    } else {
        window.window_rect
    };
    rect.width() > 0
        && rect.height() > 0
        && pt.x >= rect.left
        && pt.x < rect.right
        && pt.y >= rect.top
        && pt.y < rect.bottom
}
