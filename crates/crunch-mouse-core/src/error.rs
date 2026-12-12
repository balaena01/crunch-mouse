use thiserror::Error;

use crate::coords::StaleSnapshotReason;
use crate::mode::OperationMode;
use crate::window::WindowId;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("emergency stop is active: {reason}")]
    EmergencyStopActive { reason: String },

    #[error("cursor not found: {cursor_id}")]
    CursorNotFound { cursor_id: String },

    #[error("cursor '{cursor_id}' belongs to agent '{owner}', not '{requester}'")]
    CursorOwnerMismatch {
        cursor_id: String,
        owner: String,
        requester: String,
    },

    #[error("agent '{agent_id}' is currently {state}")]
    AgentNotActive { agent_id: String, state: String },

    #[error("agent '{agent_id}' was paused due to human intervention on window {window_id} (policy: {policy})")]
    PausedByHuman {
        agent_id: String,
        window_id: WindowId,
        policy: String,
    },

    #[error("window {window_id} is not acquired by agent '{agent_id}'")]
    WindowNotAcquired {
        window_id: WindowId,
        agent_id: String,
    },

    #[error("window {window_id} is already owned by agent '{owner}'")]
    WindowAlreadyOwned { window_id: WindowId, owner: String },

    #[error("resource '{resource}' is locked by {holders} (cannot grant {requested_mode})")]
    ResourceLocked {
        resource: String,
        holders: String,
        requested_mode: String,
    },

    #[error("circular resource dependency detected for agent '{agent_id}' requesting '{resource}': {cycle}")]
    CircularResourceDependency {
        agent_id: String,
        resource: String,
        cycle: String,
    },

    #[error("dialog inheritance denied for dialog {dialog_window} (parent {parent_window}): {reason}")]
    DialogInheritanceDenied {
        parent_window: WindowId,
        dialog_window: WindowId,
        reason: String,
    },

    #[error("operation '{operation}' denied for agent '{agent_id}': {reason}")]
    PermissionDenied {
        agent_id: String,
        operation: String,
        reason: String,
    },

    #[error("operation '{operation}' is forbidden in {mode:?} mode: {reason}")]
    ModeViolation {
        mode: OperationMode,
        operation: String,
        reason: String,
    },

    #[error("snapshot '{snapshot_id}' is stale: {reason}")]
    StaleSnapshot {
        snapshot_id: String,
        reason: StaleSnapshotReason,
    },

    #[error("snapshot not found: {snapshot_id}")]
    SnapshotNotFound { snapshot_id: String },

    #[error("no compatible non-interfering backend available: {reason}")]
    NoCompatibleBackend { reason: String },

    #[error("backend execution failed ({backend}): {message}")]
    BackendExecutionFailed { backend: String, message: String },

    /// The request might have reached the application. Never retry or replay it automatically.
    #[error("Delivery uncertain ({backend}). Check the target before continuing. / 操作の結果が不明です。続ける前に対象を確認してください。")]
    DeliveryUncertain { backend: String },

    #[error("Target changed or is ambiguous. Refresh the target. / 操作対象を特定できません。対象を再取得してください。")]
    TargetMismatch,

    #[error("invalid coordinate transform: {reason}")]
    InvalidCoordinate { reason: String },

    #[error("invalid window id format: {raw}")]
    InvalidWindowId { raw: String },

    #[error("window not found or closed: {window_id}")]
    WindowNotFound { window_id: WindowId },

    #[error("formal kernel rejected '{operation}': {reason}")]
    KernelRejected { operation: String, reason: String },

    #[error("I/O error: {reason}")]
    IoError { reason: String },
}
