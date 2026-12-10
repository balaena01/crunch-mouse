pub mod app_adapter;
pub mod cdp;
pub mod image_ops;
pub mod lean_kernel;
pub mod platform;
pub mod runtime;
pub mod stub_backend;

pub use app_adapter::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
pub use cdp::{validate_loopback_host, CdpBackend, CdpEndpointConfig};
pub use image_ops::{
    crop_rgba, draw_coordinate_grid_rgba, encode_jpeg, encode_png, finalize_capture,
    finalize_capture_with_prev, fnv1a_64, maybe_downscale, CaptureOptions, RgbaImage,
};
pub use lean_kernel::{build_kernel_gate, discover_kernel_binary, LeanKernelGate};
pub use platform::{
    HotkeyConfig, HotkeyHost, NoopSideEffectProbe, OverlayHost, OverlayStats, PlatformBackend,
    PlatformCapabilities, SideEffectProbe,
};
pub use runtime::{ConfigurableBackend, MouseRuntime, RuntimeConfig};
pub use stub_backend::StubPlatformBackend;
