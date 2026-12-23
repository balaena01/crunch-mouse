pub mod event_filter;
pub mod model;
pub mod protocol;

#[cfg(any(test, all(target_os = "macos", feature = "screen-capture-kit")))]
mod stream;
#[cfg(all(feature = "screen-capture-kit", any(target_os = "macos", test)))]
mod sck;

#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "macos")]
pub mod backend;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
mod event_tap;
#[cfg(target_os = "macos")]
pub(crate) mod ffi;
#[cfg(target_os = "macos")]
pub mod hotkey;
#[cfg(target_os = "macos")]
pub mod overlay;
#[cfg(target_os = "macos")]
pub mod pid_input;
#[cfg(target_os = "macos")]
pub mod window;

pub use model::{
    bsd_start_time_to_100ns, build_screencapture_args, classify_mac_window_liveness,
    classify_macos_dialog, decode_ax_element_id, decode_png_to_rgba, encode_ax_element_id,
    infer_macos_backends, is_macos_password_role, is_operable_mac_window,
    select_monitor_for_window, window_info_from_record, MacWindowRecord, MacosPermissionsStatus,
};
pub use protocol::{
    decode_json_line, desktop_top_left_to_cocoa_rect, encode_json_line, map_hotkey_config_to_macos,
    render_cursor_rgba_premultiplied, select_helper_executable, win_modifiers_to_carbon,
    win_vk_to_carbon_keycode, HotkeyHelperEvent, MacHotkeySpec, OverlayHelperCommand,
    OverlayHelperEvent, CARBON_CMD_KEY, CARBON_CONTROL_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY,
    K_VK_ESCAPE, OVERLAY_HOTSPOT_X, OVERLAY_HOTSPOT_Y, OVERLAY_PANEL_H, OVERLAY_PANEL_W,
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
    CdpEndpointConfig, ConfigurableBackend, HotkeyConfig, HotkeyHost, JsonRpcAppAdapter,
    JsonRpcAppAdapterConfig, LeanKernelGate, MouseRuntime, OverlayHost, OverlayStats,
    PlatformBackend, PlatformCapabilities, RuntimeConfig,
};
#[cfg(target_os = "macos")]
pub use ffi::has_gui_window_server_session;
#[cfg(target_os = "macos")]
pub use hotkey::{run_macos_hotkey_helper, MacosHotkeyManager};
#[cfg(target_os = "macos")]
pub use overlay::{run_macos_overlay_helper, MacosOverlayManager};
#[cfg(target_os = "macos")]
pub use pid_input::MacPidKeyboardBackend;
#[cfg(target_os = "macos")]
pub use window::{
    discover_owned_dialogs, enumerate_windows, get_frontmost_window_id, get_physical_cursor_pos,
    is_window_alive, list_monitors, monitor_for_window, query_tcc_permissions, resolve_window_id,
    sample_macos_human_activity,
};
