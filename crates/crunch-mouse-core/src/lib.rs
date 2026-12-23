pub mod adapter;
pub mod backend;
pub mod coords;
pub mod cursor;
pub mod dialog;
pub mod diff;
pub mod engine;
pub mod error;
pub mod human;
pub mod kernel;
pub mod mode;
pub mod permissions;
pub mod replay;
pub mod resources;
pub mod ui;
pub mod window;

pub use adapter::{AdapterInfo, AdapterRegistry, AppAdapter, AppAdapterBackend};
pub use backend::{
    BackendCapabilities, BackendKind, BackendSelector, DispatchCheck, ElementAction,
    ExecutionOutcome, InputAction, InputBackend, SideEffectReport, VerificationStatus,
};
pub use coords::{
    CoordinateContext, CoordinateSpace, MonitorInfo, PointF64, PointI32, RectI32, SizeU32,
    SnapshotMeta, SnapshotValidator, StaleSnapshotReason,
};
pub use cursor::{
    CharacterProfile, CursorColor, CursorStatus, DragState, MouseButton, MouseButtonState,
    ScrollState, VirtualCursor,
};
pub use dialog::{validate_dialog_inheritance, DialogInfo, DialogInheritancePolicy, DialogKind};
pub use diff::{compute_image_diff, draw_diff_overlay_rgba, ChangedRegion, ImageDiffResult};
pub use engine::{
    AuditEntry, EngineEvent, EngineSnapshot, EngineState, EventRecord, HandoffOutcome,
    HeldInputRelease,
};
pub use error::CoreError;
pub use human::{
    AcquiredWindowTarget, HumanActivitySample, HumanPauseRecord, HumanPreemptionTracker,
    PreemptionTransition, ResumePolicy, UNKNOWN_CURSOR_POS,
};
pub use kernel::{
    compute_avg_p95, default_formal_guarantee_boundary, default_os_runtime_boundary,
    default_proven_theorems, os_runtime_boundary_for_platform, KernelAgentStatus, KernelDecision,
    KernelGate, KernelMode, KernelRequest, KernelResource, KernelStatus, RustMirrorGate,
};
pub use mode::OperationMode;
pub use permissions::{
    default_denied_apps, AgentPermissions, AllowedOp, SensitiveActionCategory, UntrustedData,
};
pub use replay::{
    is_entry_redacted, ReplayMode, ReplayStepResult, ReplayStepStatus, ReplaySummary,
};
pub use resources::{LockGrant, LockMode, LockWaitPolicy, ResourceKind, ResourceManager};
pub use ui::{
    CaptureResult, CaptureStatus, CaptureTarget, FieldProtection, ImageFormat, RedactionReport,
    UiElementNode, UiSnapshotDigest, UiTreeSnapshot, WindowLiveness,
};
pub use window::{WindowId, WindowInfo};
