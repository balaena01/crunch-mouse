pub mod model;

#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "macos")]
pub mod backend;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
pub(crate) mod ffi;
#[cfg(target_os = "macos")]
pub mod window;

pub use model::{
    bsd_start_time_to_100ns, build_screencapture_args, classify_macos_dialog, decode_ax_element_id,
    decode_png_to_rgba, encode_ax_element_id, infer_macos_backends, is_macos_password_role,
    is_operable_mac_window, select_monitor_for_window, window_info_from_record, MacWindowRecord,
    MacosPermissionsStatus,
};

#[cfg(target_os = "macos")]
pub use ax::MacAxBackend;
#[cfg(target_os = "macos")]
pub use backend::{MacosBackend, MacosRuntime, MacosSideEffectProbe};
#[cfg(target_os = "macos")]
pub use capture::MacosCaptureCache;
#[cfg(target_os = "macos")]
pub use crunch_mouse_runtime::{
    build_kernel_gate, discover_kernel_binary, validate_loopback_host, CaptureOptions, CdpBackend,
    CdpEndpointConfig, ConfigurableBackend, HotkeyConfig, JsonRpcAppAdapter,
    JsonRpcAppAdapterConfig, LeanKernelGate, MouseRuntime, OverlayHost, OverlayStats,
    PlatformBackend, PlatformCapabilities, RuntimeConfig,
};
#[cfg(target_os = "macos")]
pub use window::{
    discover_owned_dialogs, enumerate_windows, get_frontmost_window_id, get_physical_cursor_pos,
    is_window_alive, list_monitors, monitor_for_window, query_tcc_permissions, resolve_window_id,
    sample_macos_human_activity,
};
