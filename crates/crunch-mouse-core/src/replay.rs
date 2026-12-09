use serde::{Deserialize, Serialize};

use crate::engine::AuditEntry;

/// Replay execution mode (FR-030).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayMode {
    /// Visual-only replay on the transparent virtual cursor overlay (zero OS input dispatched).
    #[default]
    Visual,
    /// Re-executes recorded actions only after re-verifying window identity, geometry,
    /// permissions, operation mode, and the Lean 4 formal kernel; skips `[REDACTED]` secrets.
    Execute,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStepStatus {
    ReplayedVisual,
    ReplayedExecuted,
    SkippedRedacted,
    SkippedNoPayload,
    RejectedStale,
    RejectedUnauthorized,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayStepResult {
    pub seq: u64,
    pub agent_id: String,
    pub action: String,
    pub status: ReplayStepStatus,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub mode: ReplayMode,
    pub total_entries: usize,
    pub replayed: usize,
    pub skipped_redacted: usize,
    pub rejected: usize,
    pub failed: usize,
    pub steps: Vec<ReplayStepResult>,
}

/// Returns true if an `AuditEntry` contained redacted sensitive/password data that MUST NEVER be replayed.
pub fn is_entry_redacted(entry: &AuditEntry) -> bool {
    entry.detail.contains("[REDACTED]")
}
