pub mod app_adapter;
pub mod browser_cdp;
pub mod cdp;
mod frames;
mod held;
pub mod image_ops;
mod loopback;
mod order;
pub use frames::{DeliveryOptions, FrameCache, FrameRequest, FrameTransfer};
pub mod lean_kernel;
pub mod platform;
pub mod redaction;
pub mod runtime;
pub mod stub_backend;
mod verify;
pub mod wait;

pub use verify::{ActionExpectation, ActionOptions};
pub use wait::{
    OwnerGenCheck, QueuedContext, WaitCondition, WaitMatchMode, WaitOptions, WaitOutcome,
    WaitPauseReason, WaitStatus, WaitTimeoutReason, MAX_CONCURRENT_WAITS, WAIT_DEFAULT_MAX_DEPTH,
    WAIT_DEFAULT_MAX_NODES, WAIT_DEFAULT_POLL_INTERVAL_MS, WAIT_DEFAULT_TIMEOUT_MS,
    WAIT_MAX_DEPTH, WAIT_MAX_NODES, WAIT_MAX_POLL_INTERVAL_MS, WAIT_MAX_TEXT_BYTES,
    WAIT_MAX_TEXT_CHARS, WAIT_MAX_TIMEOUT_MS, WAIT_MIN_POLL_INTERVAL_MS, WAIT_SINGLE_POLL_CAP_MS,
};

pub use app_adapter::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
pub use cdp::{validate_loopback_host, CdpBackend, CdpEndpointConfig};
pub use image_ops::{
    client_bounds, crop_rgba, crop_to_bounds, draw_coordinate_grid_rgba, encode_jpeg, encode_png,
    finalize_capture, finalize_capture_with_prev, fnv1a_64, invalid_crop, maybe_downscale,
    CaptureOptions, RgbaImage,
};
pub use lean_kernel::{build_kernel_gate, discover_kernel_binary, LeanKernelGate};
pub use platform::{
    EnvironmentReport, HotkeyConfig, HotkeyHost, NoopSideEffectProbe, OverlayHost, OverlayStats,
    PlatformBackend, PlatformCapabilities, SideEffectProbe,
};
pub use redaction::{RedactionGate, SecureFieldScan, SECURE_SCAN_BUDGET};
pub use runtime::{ConfigurableBackend, MouseRuntime, RuntimeConfig};
pub use stub_backend::StubPlatformBackend;
