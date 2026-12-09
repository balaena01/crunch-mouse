use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::{BackendKind, InputAction, VerificationStatus};
use crate::coords::{PointI32, SnapshotMeta, SnapshotValidator};
use crate::cursor::{CursorColor, CursorStatus, DragState, MouseButton, VirtualCursor};
use crate::error::CoreError;
use crate::mode::OperationMode;
use crate::permissions::{AgentPermissions, AllowedOp};
use crate::window::{WindowId, WindowInfo};

/// Managed resource kinds (FR-016 / FR-017 / FR-020 seam for Phase 2 & Lean 4 kernel).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceKind {
    Window { window_id: WindowId },
    UiElement { window_id: WindowId, element_id: String },
    Process { pid: u32 },
    ApplicationSession { app_name: String },
    Clipboard,
    ForegroundFocus,
    PhysicalInput,
    DisplayConfiguration,
}

/// Held virtual input states that must be released during emergency stop or crash cleanup (FR-019 / FR-027).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldInputRelease {
    pub cursor_id: String,
    pub agent_id: String,
    pub target_window: Option<WindowId>,
    pub position: PointI32,
    pub pressed_buttons: Vec<MouseButton>,
    pub held_keys: Vec<String>,
}

/// Structured audit log record (FR-029 / FR-030 seam).
/// Never stores plaintext sensitive/password strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_ms: u64,
    pub agent_id: String,
    pub task_id: Option<String>,
    pub target_window: Option<WindowId>,
    pub action: String,
    pub detail: String,
    pub backend: Option<BackendKind>,
    pub verification: VerificationStatus,
    pub error: Option<String>,
}

/// Engine event notification record (FR-023 seam).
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
    WindowAcquired {
        window_id: WindowId,
        agent_id: String,
    },
    WindowReleased {
        window_id: WindowId,
        agent_id: String,
    },
    AgentPaused {
        agent_id: String,
    },
    AgentResumed {
        agent_id: String,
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
    pub emergency_stopped: bool,
    pub emergency_stop_reason: Option<String>,
    pub cursors: Vec<VirtualCursor>,
    pub window_owners: Vec<(WindowId, String)>,
    pub paused_agents: Vec<String>,
    pub audit_count: usize,
}

/// Pure, Win32-independent state machine for crunch-mouse.
///
/// Enforces ownership, permissions, mode invariants, snapshot freshness, and
/// emergency stop latching. Designed as the direct seam where Phase 2
/// multi-agent locks and Phase 3's Lean 4 verified kernel plug in.
#[derive(Debug, Default)]
pub struct EngineState {
    mode: OperationMode,
    emergency_stopped: bool,
    emergency_stop_reason: Option<String>,
    cursors: HashMap<String, VirtualCursor>,
    window_owners: HashMap<WindowId, String>,
    paused_agents: HashSet<String>,
    snapshots: HashMap<String, SnapshotMeta>,
    next_cursor_seq: u64,
    next_snapshot_gen: u64,
    audit_log: Vec<AuditEntry>,
    events: Vec<EngineEvent>,
}

impl EngineState {
    pub fn new(mode: OperationMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    pub fn mode(&self) -> OperationMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: OperationMode) {
        self.mode = mode;
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.emergency_stopped
    }

    pub fn emergency_stop_reason(&self) -> Option<&str> {
        self.emergency_stop_reason.as_deref()
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Creates a new independent virtual cursor (FR-001 / FR-002).
    pub fn create_cursor(
        &mut self,
        agent_id: impl Into<String>,
        color: Option<CursorColor>,
        permissions: Option<AgentPermissions>,
        task_id: Option<String>,
    ) -> Result<VirtualCursor, CoreError> {
        self.ensure_not_stopped()?;
        let agent_id = agent_id.into();
        let seq = self.next_cursor_seq;
        self.next_cursor_seq += 1;
        let cursor_id = format!("cur-{seq}");
        let chosen_color = color.unwrap_or_else(|| CursorColor::for_index(seq as usize));
        let mut cursor = VirtualCursor::new(&agent_id, &cursor_id, chosen_color);
        if let Some(perms) = permissions {
            cursor.permissions = perms;
        }
        cursor.task_id = task_id;
        if self.paused_agents.contains(&agent_id) {
            cursor.status = CursorStatus::Paused;
        }
        self.cursors.insert(cursor_id.clone(), cursor.clone());
        self.events.push(EngineEvent::CursorCreated {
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
        self.events.push(EngineEvent::CursorDestroyed {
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

    /// Assigns exclusive operational ownership of a window to `agent_id` (FR-014 / FR-017).
    pub fn acquire_window(
        &mut self,
        agent_id: &str,
        window: &WindowInfo,
        cursor_id: Option<&str>,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        if self.paused_agents.contains(agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "paused".into(),
            });
        }

        // Validate permissions of the cursor (if specified) or any cursor belonging to agent_id.
        if let Some(cid) = cursor_id {
            let cursor = self.get_cursor_checked(cid, agent_id)?;
            if !cursor.permissions.allows_app(&window.app_name) {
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

        if let Some(existing_owner) = self.window_owners.get(&window.window_id) {
            if existing_owner != agent_id {
                return Err(CoreError::WindowAlreadyOwned {
                    window_id: window.window_id,
                    owner: existing_owner.clone(),
                });
            }
        } else {
            self.window_owners
                .insert(window.window_id, agent_id.to_string());
            self.events.push(EngineEvent::WindowAcquired {
                window_id: window.window_id,
                agent_id: agent_id.to_string(),
            });
        }

        if let Some(cid) = cursor_id {
            if let Some(cursor) = self.cursors.get_mut(cid) {
                cursor.target_window = Some(window.window_id);
            }
        }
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
                for cursor in self.cursors.values_mut() {
                    if cursor.agent_id == agent_id && cursor.target_window == Some(window_id) {
                        cursor.target_window = None;
                    }
                }
                self.events.push(EngineEvent::WindowReleased {
                    window_id,
                    agent_id: agent_id.to_string(),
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

    pub fn owner_of(&self, window_id: WindowId) -> Option<&str> {
        self.window_owners.get(&window_id).map(String::as_str)
    }

    /// Registers a captured screenshot's metadata and assigns a monotonic generation (FR-010).
    pub fn register_snapshot(&mut self, mut meta: SnapshotMeta) -> SnapshotMeta {
        self.next_snapshot_gen += 1;
        meta.generation = self.next_snapshot_gen;
        if meta.snapshot_id.is_empty() {
            meta.snapshot_id = format!("snap-{}", meta.generation);
        }
        self.snapshots.insert(meta.snapshot_id.clone(), meta.clone());
        // Bound memory usage while keeping recent snapshots available.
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

    /// Central authorization gate invoked before ANY GUI mutation (FR-007 / FR-014 / FR-024 / FR-027).
    pub fn authorize_action(
        &mut self,
        agent_id: &str,
        cursor_id: &str,
        live_window: &WindowInfo,
        action: &InputAction,
        snapshot_id: Option<&str>,
    ) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;

        if self.paused_agents.contains(agent_id) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: "paused".into(),
            });
        }

        let cursor = self.get_cursor_checked(cursor_id, agent_id)?.clone();
        if matches!(cursor.status, CursorStatus::Paused | CursorStatus::Stopped) {
            return Err(CoreError::AgentNotActive {
                agent_id: agent_id.to_string(),
                state: format!("{:?}", cursor.status).to_lowercase(),
            });
        }

        // Enforce window acquisition (FR-014).
        match self.window_owners.get(&live_window.window_id) {
            Some(owner) if owner == agent_id => {}
            _ => {
                self.events.push(EngineEvent::SecurityDenied {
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
                if !cursor.permissions.allows_app(&win.app_name) {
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
        self.paused_agents.insert(agent_id.to_string());
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == agent_id && cursor.status != CursorStatus::Stopped {
                cursor.status = CursorStatus::Paused;
            }
        }
        self.events.push(EngineEvent::AgentPaused {
            agent_id: agent_id.to_string(),
        });
    }

    pub fn resume_agent(&mut self, agent_id: &str) -> Result<(), CoreError> {
        self.ensure_not_stopped()?;
        self.paused_agents.remove(agent_id);
        for cursor in self.cursors.values_mut() {
            if cursor.agent_id == agent_id && cursor.status == CursorStatus::Paused {
                cursor.status = CursorStatus::Idle;
            }
        }
        self.events.push(EngineEvent::AgentResumed {
            agent_id: agent_id.to_string(),
        });
        Ok(())
    }

    /// Latches global emergency stop (FR-027).
    ///
    /// Immediately blocks all future operations, marks all cursors `Stopped`,
    /// clears button/key hold state, and returns every held button/key so the
    /// OS backend can dispatch release events cleanly.
    pub fn trigger_emergency_stop(&mut self, reason: impl Into<String>) -> Vec<HeldInputRelease> {
        let reason = reason.into();
        self.emergency_stopped = true;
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
        self.events
            .push(EngineEvent::EmergencyStopTriggered { reason });
        releases
    }

    /// Explicit reset of emergency stop (human-initiated).
    pub fn reset_emergency_stop(&mut self) {
        self.emergency_stopped = false;
        self.emergency_stop_reason = None;
        for cursor in self.cursors.values_mut() {
            if cursor.status == CursorStatus::Stopped {
                cursor.status = if self.paused_agents.contains(&cursor.agent_id) {
                    CursorStatus::Paused
                } else {
                    CursorStatus::Idle
                };
                cursor.activity_label.clear();
            }
        }
        self.events.push(EngineEvent::EmergencyStopReset);
    }

    /// Appends an audit entry, automatically redacting sensitive text (FR-029 / FR-030).
    #[allow(clippy::too_many_arguments)]
    pub fn record_audit(
        &mut self,
        agent_id: impl Into<String>,
        task_id: Option<String>,
        target_window: Option<WindowId>,
        action: &InputAction,
        backend: Option<BackendKind>,
        verification: VerificationStatus,
        error: Option<String>,
    ) {
        let detail = match action {
            InputAction::TypeText { text, sensitive } => {
                if *sensitive {
                    format!("<redacted {} chars>", text.chars().count())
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
            } => format!("{element_id}:{element_action:?}"),
        };

        self.audit_log.push(AuditEntry {
            timestamp_ms: Self::now_ms(),
            agent_id: agent_id.into(),
            task_id,
            target_window,
            action: action.name().to_string(),
            detail,
            backend,
            verification,
            error,
        });
    }

    pub fn audit_log(&self) -> &[AuditEntry] {
        &self.audit_log
    }

    pub fn drain_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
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
            emergency_stopped: self.emergency_stopped,
            emergency_stop_reason: self.emergency_stop_reason.clone(),
            cursors: self.cursors(),
            window_owners: owners,
            paused_agents: paused,
            audit_count: self.audit_log.len(),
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
