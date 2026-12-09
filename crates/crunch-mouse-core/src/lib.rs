pub mod backend;
pub mod coords;
pub mod cursor;
pub mod engine;
pub mod error;
pub mod mode;
pub mod permissions;
pub mod ui;
pub mod window;

pub use backend::{
    BackendCapabilities, BackendKind, BackendSelector, ElementAction, ExecutionOutcome,
    InputAction, InputBackend, SideEffectReport, VerificationStatus,
};
pub use coords::{
    CoordinateContext, CoordinateSpace, MonitorInfo, PointF64, PointI32, RectI32, SizeU32,
    SnapshotMeta, SnapshotValidator, StaleSnapshotReason,
};
pub use cursor::{
    CursorColor, CursorStatus, DragState, MouseButton, MouseButtonState, ScrollState, VirtualCursor,
};
pub use engine::{AuditEntry, EngineEvent, EngineSnapshot, EngineState, HeldInputRelease, ResourceKind};
pub use error::CoreError;
pub use mode::OperationMode;
pub use permissions::{AgentPermissions, AllowedOp, SensitiveActionCategory, UntrustedData};
pub use ui::{CaptureResult, CaptureStatus, CaptureTarget, UiElementNode, UiSnapshotDigest, UiTreeSnapshot};
pub use window::{WindowId, WindowInfo};
