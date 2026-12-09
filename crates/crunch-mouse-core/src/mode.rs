use serde::{Deserialize, Serialize};

/// Operation isolation mode (FR-007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OperationMode {
    /// Default. Forbids any interference with human cursor, foreground focus,
    /// physical keyboard, or shared clipboard. Unsupported operations fail cleanly.
    #[default]
    StrictIsolated,
    /// Temporary shared resource usage only with explicit human approval.
    Cooperative,
    /// Full physical input delegation only when explicitly granted by the human.
    Exclusive,
}

impl OperationMode {
    pub const fn allows_shared_physical_input(self) -> bool {
        matches!(self, Self::Exclusive)
    }

    pub const fn allows_focus_steal(self) -> bool {
        matches!(self, Self::Cooperative | Self::Exclusive)
    }

    pub const fn forbids_fallback_to_interfering(self) -> bool {
        matches!(self, Self::StrictIsolated)
    }
}
