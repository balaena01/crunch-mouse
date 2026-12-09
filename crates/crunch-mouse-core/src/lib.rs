pub mod backend;
pub mod coords;
pub mod cursor;
pub mod dialog;
pub mod engine;
pub mod error;
pub mod human;
pub mod mode;
pub mod permissions;
pub mod resources;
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
pub use dialog::{validate_dialog_inheritance, DialogInfo, DialogInheritancePolicy, DialogKind};
pub use engine::{
    AuditEntry, EngineEvent, EngineSnapshot, EngineState, EventRecord, HeldInputRelease,
};
pub use error::CoreError;
pub use human::{
    AcquiredWindowTarget, HumanActivitySample, HumanPauseRecord, HumanPreemptionTracker,
    PreemptionTransition, ResumePolicy,
};
pub use mode::OperationMode;
pub use permissions::{AgentPermissions, AllowedOp, SensitiveActionCategory, UntrustedData};
pub use resources::{LockGrant, LockMode, LockWaitPolicy, ResourceKind, ResourceManager};
pub use ui::{
    CaptureResult, CaptureStatus, CaptureTarget, UiElementNode, UiSnapshotDigest, UiTreeSnapshot,
};
pub use window::{WindowId, WindowInfo};
