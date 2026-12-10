#![cfg(target_os = "linux")]

pub mod atspi;
pub mod backend;
pub mod procfs;
pub mod virtual_display;
pub mod x11_capture;
pub mod x11_human;
pub mod x11_overlay;
pub mod x11_window;

pub use atspi::AtSpi2Backend;
pub use backend::{LinuxBackend, LinuxRuntime, LinuxSideEffectProbe};
pub use crunch_mouse_runtime::{
    build_kernel_gate, discover_kernel_binary, validate_loopback_host, CaptureOptions, CdpBackend,
    CdpEndpointConfig, ConfigurableBackend, HotkeyConfig, JsonRpcAppAdapter,
    JsonRpcAppAdapterConfig, LeanKernelGate, MouseRuntime, OverlayHost, OverlayStats,
    PlatformBackend, PlatformCapabilities, RuntimeConfig,
};
pub use procfs::{get_process_name, get_process_start_time_100ns, is_process_elevated};
pub use virtual_display::{
    find_free_display_number, VirtualDisplayConfig, VirtualDisplayInputBackend, VirtualDisplayKind,
    VirtualDisplayRegistry, VirtualDisplaySession,
};
pub use x11_capture::{capture_window_rgba, convert_x11_zpixmap_to_rgba, X11CaptureCache};
pub use x11_human::sample_x11_human_activity;
pub use x11_overlay::X11OverlayManager;
pub use x11_window::{infer_linux_backends, X11Client};
