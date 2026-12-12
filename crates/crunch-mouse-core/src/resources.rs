use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::mode::OperationMode;
use crate::window::WindowId;

/// All 8 managed operation resource kinds (FR-016 / FR-020 seam for Phase 3 Lean 4 kernel).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceKind {
    Window { window_id: WindowId },
    UiElement { window_id: WindowId, element_id: String },
    Process { pid: u32 },
    AppSession { app_name: String },
    Clipboard,
    ForegroundFocus,
    PhysicalInput,
    DisplayConfiguration,
}

impl ResourceKind {
    /// Returns true if this resource is a shared OS physical/human resource forbidden in `STRICT_ISOLATED`.
    pub fn is_forbidden_in_strict_isolated(&self) -> bool {
        matches!(
            self,
            Self::Clipboard | Self::ForegroundFocus | Self::PhysicalInput
        )
    }

    pub fn canonical(&self) -> String {
        match self {
            Self::Window { window_id } => format!("window:{window_id}"),
            Self::UiElement {
                window_id,
                element_id,
            } => format!("ui_element:{window_id}:{element_id}"),
            Self::Process { pid } => format!("process:{pid}"),
            Self::AppSession { app_name } => {
                format!("app_session:{}", app_name.to_ascii_lowercase())
            }
            Self::Clipboard => "clipboard".to_string(),
            Self::ForegroundFocus => "foreground_focus".to_string(),
            Self::PhysicalInput => "physical_input".to_string(),
            Self::DisplayConfiguration => "display_configuration".to_string(),
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// Concurrency mode for resource locks (FR-017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockMode {
    SharedRead,
    #[default]
    ExclusiveWrite,
}

/// Policy when a requested resource is currently held by another agent (FR-017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum LockWaitPolicy {
    #[default]
    FailFast,
    WaitTimeout { timeout_ms: u64 },
}

/// Snapshot of an active lock grant for diagnostics and audit logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockGrant {
    pub resource: ResourceKind,
    pub holder: String,
    pub mode: LockMode,
    pub acquired_at_ms: u64,
}

#[derive(Debug, Default, Clone)]
struct LockSlot {
    exclusive_holder: Option<(String, u64)>,
    shared_readers: HashMap<String, u64>,
}

impl LockSlot {
    fn is_empty(&self) -> bool {
        self.exclusive_holder.is_none() && self.shared_readers.is_empty()
    }

    fn holders(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some((ref h, _)) = self.exclusive_holder {
            out.push(h.clone());
        }
        for r in self.shared_readers.keys() {
            if !out.contains(r) {
                out.push(r.clone());
            }
        }
        out.sort();
        out
    }
}

/// Multi-agent operation resource lock manager with shared/exclusive locks,
/// `STRICT_ISOLATED` enforcement, and lock-graph cycle detection (FR-016 / FR-017 / FR-020).
#[derive(Debug, Default)]
pub struct ResourceManager {
    slots: HashMap<ResourceKind, LockSlot>,
    /// Active wait-for edges (`waiting_agent -> target_resource`) for deadlock/cycle detection.
    wait_edges: HashMap<String, ResourceKind>,
}

impl ResourceManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks whether `agent_id` waiting for `target` would form a cycle in the wait-for graph.
    pub fn detect_cycle(&self, agent_id: &str, target: &ResourceKind) -> Option<Vec<String>> {
        let mut visited: HashSet<String> = HashSet::new();
        let mut path = vec![agent_id.to_string()];

        fn dfs(
            mgr: &ResourceManager,
            target_res: &ResourceKind,
            origin: &str,
            depth: usize,
            visited: &mut HashSet<String>,
            path: &mut Vec<String>,
        ) -> bool {
            let Some(slot) = mgr.slots.get(target_res) else {
                return false;
            };
            for holder in slot.holders() {
                if holder == origin {
                    if depth > 0 {
                        path.push(holder);
                        return true;
                    }
                    continue;
                }
                if visited.insert(holder.clone()) {
                    path.push(holder.clone());
                    if let Some(next_res) = mgr.wait_edges.get(&holder) {
                        if dfs(mgr, next_res, origin, depth + 1, visited, path) {
                            return true;
                        }
                    }
                    path.pop();
                }
            }
            false
        }

        if dfs(self, target, agent_id, 0, &mut visited, &mut path) {
            Some(path)
        } else {
            None
        }
    }

    /// Records a wait edge for `agent_id -> target` after verifying it introduces no cycle.
    pub fn register_wait(
        &mut self,
        agent_id: &str,
        target: &ResourceKind,
    ) -> Result<(), CoreError> {
        if let Some(cycle) = self.detect_cycle(agent_id, target) {
            return Err(CoreError::CircularResourceDependency {
                agent_id: agent_id.to_string(),
                resource: target.canonical(),
                cycle: cycle.join(" -> "),
            });
        }
        self.wait_edges.insert(agent_id.to_string(), target.clone());
        Ok(())
    }

    pub fn clear_wait(&mut self, agent_id: &str) {
        self.wait_edges.remove(agent_id);
    }

    /// Attempts to acquire `resource` in `lock_mode` for `agent_id`.
    ///
    /// Enforces:
    /// - `STRICT_ISOLATED` forbids `Clipboard`, `ForegroundFocus`, and `PhysicalInput`.
    /// - Concurrent `SharedRead` locks are allowed when no `ExclusiveWrite` holds the resource.
    /// - Re-entrant acquisition by the same agent (or upgrading own sole `SharedRead` to `ExclusiveWrite`) is allowed.
    /// - Rejects cycles in the wait-for graph cleanly with `CoreError::CircularResourceDependency`.
    pub fn check_acquire(
        &self,
        agent_id: &str,
        resource: &ResourceKind,
        lock_mode: LockMode,
        op_mode: OperationMode,
    ) -> Result<(), CoreError> {
        if op_mode == OperationMode::StrictIsolated && resource.is_forbidden_in_strict_isolated() {
            return Err(CoreError::ModeViolation {
                mode: op_mode,
                operation: format!("acquire_resource({})", resource.canonical()),
                reason: "shared OS physical/clipboard/focus resources are prohibited in STRICT_ISOLATED mode".into(),
            });
        }

        if let Some(slot) = self.slots.get(resource) {
            match lock_mode {
                LockMode::SharedRead => {
                    if let Some((ref holder, _)) = slot.exclusive_holder {
                        if holder != agent_id {
                            if let Some(cycle) = self.detect_cycle(agent_id, resource) {
                                return Err(CoreError::CircularResourceDependency {
                                    agent_id: agent_id.to_string(),
                                    resource: resource.canonical(),
                                    cycle: cycle.join(" -> "),
                                });
                            }
                            return Err(CoreError::ResourceLocked {
                                resource: resource.canonical(),
                                holders: holder.clone(),
                                requested_mode: "shared_read".into(),
                            });
                        }
                    }
                }
                LockMode::ExclusiveWrite => {
                    if let Some((ref holder, _)) = slot.exclusive_holder {
                        if holder != agent_id {
                            if let Some(cycle) = self.detect_cycle(agent_id, resource) {
                                return Err(CoreError::CircularResourceDependency {
                                    agent_id: agent_id.to_string(),
                                    resource: resource.canonical(),
                                    cycle: cycle.join(" -> "),
                                });
                            }
                            return Err(CoreError::ResourceLocked {
                                resource: resource.canonical(),
                                holders: holder.clone(),
                                requested_mode: "exclusive_write".into(),
                            });
                        }
                    }
                    let other_readers: Vec<String> = slot
                        .shared_readers
                        .keys()
                        .filter(|r| r.as_str() != agent_id)
                        .cloned()
                        .collect();
                    if !other_readers.is_empty() {
                        if let Some(cycle) = self.detect_cycle(agent_id, resource) {
                            return Err(CoreError::CircularResourceDependency {
                                agent_id: agent_id.to_string(),
                                resource: resource.canonical(),
                                cycle: cycle.join(" -> "),
                            });
                        }
                        return Err(CoreError::ResourceLocked {
                            resource: resource.canonical(),
                            holders: other_readers.join(", "),
                            requested_mode: "exclusive_write".into(),
                        });
                    }
                }
            }
        }

        Ok(())
    }

    pub fn acquire(
        &mut self,
        agent_id: &str,
        resource: ResourceKind,
        lock_mode: LockMode,
        op_mode: OperationMode,
        now_ms: u64,
    ) -> Result<LockGrant, CoreError> {
        self.check_acquire(agent_id, &resource, lock_mode, op_mode)?;
        let slot = self.slots.entry(resource.clone()).or_default();
        match lock_mode {
            LockMode::SharedRead => {
                // If agent already holds ExclusiveWrite, keep ExclusiveWrite.
                if slot.exclusive_holder.as_ref().map(|(h, _)| h.as_str()) != Some(agent_id) {
                    slot.shared_readers
                        .entry(agent_id.to_string())
                        .or_insert(now_ms);
                }
            }
            LockMode::ExclusiveWrite => {
                slot.shared_readers.remove(agent_id);
                slot.exclusive_holder = Some((agent_id.to_string(), now_ms));
            }
        }
        self.wait_edges.remove(agent_id);

        Ok(LockGrant {
            resource,
            holder: agent_id.to_string(),
            mode: lock_mode,
            acquired_at_ms: now_ms,
        })
    }

    /// Releases a specific resource held by `agent_id`.
    pub fn release(&mut self, agent_id: &str, resource: &ResourceKind) -> bool {
        let mut released = false;
        let remove_slot = if let Some(slot) = self.slots.get_mut(resource) {
            if slot.exclusive_holder.as_ref().map(|(h, _)| h.as_str()) == Some(agent_id) {
                slot.exclusive_holder = None;
                released = true;
            }
            if slot.shared_readers.remove(agent_id).is_some() {
                released = true;
            }
            slot.is_empty()
        } else {
            false
        };
        if remove_slot {
            self.slots.remove(resource);
        }
        released
    }

    /// Releases all locks held by `agent_id` (used on abnormal exit / disconnect cleanup, FR-019).
    pub fn release_all_for_agent(&mut self, agent_id: &str) -> Vec<ResourceKind> {
        self.wait_edges.remove(agent_id);
        let mut released = Vec::new();
        let keys: Vec<ResourceKind> = self.slots.keys().cloned().collect();
        for key in keys {
            if self.release(agent_id, &key) {
                released.push(key);
            }
        }
        released
    }

    /// Releases all locks referencing a closed `window_id` (FR-019).
    pub fn release_all_for_window(&mut self, window_id: WindowId) -> Vec<(ResourceKind, Vec<String>)> {
        let mut removed = Vec::new();
        let keys: Vec<ResourceKind> = self
            .slots
            .keys()
            .filter(|r| match r {
                ResourceKind::Window { window_id: w } => *w == window_id,
                ResourceKind::UiElement { window_id: w, .. } => *w == window_id,
                _ => false,
            })
            .cloned()
            .collect();
        for key in keys {
            if let Some(slot) = self.slots.remove(&key) {
                removed.push((key, slot.holders()));
            }
        }
        removed
    }

    /// Checks whether another agent holds an exclusive lock on `Process { pid }`.
    pub fn conflicting_process_holder(&self, agent_id: &str, pid: u32) -> Option<String> {
        let slot = self.slots.get(&ResourceKind::Process { pid })?;
        slot.exclusive_holder
            .as_ref()
            .filter(|(h, _)| h != agent_id)
            .map(|(h, _)| h.clone())
    }

    /// Lists all active lock grants held by a specific agent.
    pub fn locks_held_by(&self, agent_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (res, slot) in &self.slots {
            if slot.exclusive_holder.as_ref().map(|(h, _)| h.as_str()) == Some(agent_id) {
                out.push(format!("{}(exclusive)", res.canonical()));
            } else if slot.shared_readers.contains_key(agent_id) {
                out.push(format!("{}(shared)", res.canonical()));
            }
        }
        out.sort();
        out
    }

    /// Returns a deterministic snapshot of all active locks.
    pub fn snapshot(&self) -> Vec<LockGrant> {
        let mut grants = Vec::new();
        for (res, slot) in &self.slots {
            if let Some((ref holder, ts)) = slot.exclusive_holder {
                grants.push(LockGrant {
                    resource: res.clone(),
                    holder: holder.clone(),
                    mode: LockMode::ExclusiveWrite,
                    acquired_at_ms: ts,
                });
            }
            for (reader, &ts) in &slot.shared_readers {
                grants.push(LockGrant {
                    resource: res.clone(),
                    holder: reader.clone(),
                    mode: LockMode::SharedRead,
                    acquired_at_ms: ts,
                });
            }
        }
        grants.sort_by(|a, b| {
            a.resource
                .canonical()
                .cmp(&b.resource.canonical())
                .then_with(|| a.holder.cmp(&b.holder))
        });
        grants
    }
}
