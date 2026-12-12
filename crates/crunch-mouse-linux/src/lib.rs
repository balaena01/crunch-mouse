pub mod hotkey_map;

#[cfg(target_os = "linux")]
pub mod atspi;
#[cfg(target_os = "linux")]
pub mod backend;
#[cfg(target_os = "linux")]
pub mod hotkey;
#[cfg(target_os = "linux")]
pub mod procfs;
#[cfg(target_os = "linux")]
pub mod virtual_display;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
pub mod x11_capture;
#[cfg(target_os = "linux")]
pub mod x11_human;
#[cfg(target_os = "linux")]
pub mod x11_overlay;
#[cfg(target_os = "linux")]
pub mod x11_window;

pub use hotkey_map::{
    expand_x11_lock_masks, find_keycode_in_mapping, map_hotkey_config_to_linux,
    win_modifiers_to_x11_bits, win_vk_to_x11_keysym, x11_state_matches_modifiers, LinuxHotkeySpec,
};

#[cfg(target_os = "linux")]
pub use atspi::AtSpi2Backend;
#[cfg(target_os = "linux")]
pub use backend::{LinuxBackend, LinuxRuntime, LinuxSideEffectProbe};
#[cfg(target_os = "linux")]
pub use crunch_mouse_runtime::{
    build_kernel_gate, discover_kernel_binary, validate_loopback_host, CaptureOptions, CdpBackend,
    CdpEndpointConfig, ConfigurableBackend, HotkeyConfig, HotkeyHost, JsonRpcAppAdapter,
    JsonRpcAppAdapterConfig, LeanKernelGate, MouseRuntime, OverlayHost, OverlayStats,
    PlatformBackend, PlatformCapabilities, RuntimeConfig,
};
#[cfg(target_os = "linux")]
pub use hotkey::LinuxHotkeyManager;
#[cfg(target_os = "linux")]
pub use procfs::{get_process_name, get_process_start_time_100ns, is_process_elevated};
#[cfg(target_os = "linux")]
pub use virtual_display::{
    find_free_display_number, VirtualDisplayConfig, VirtualDisplayInputBackend, VirtualDisplayKind,
    VirtualDisplayRegistry, VirtualDisplaySession,
};
#[cfg(target_os = "linux")]
pub use x11_capture::{capture_window_rgba, convert_x11_zpixmap_to_rgba, X11CaptureCache};
#[cfg(target_os = "linux")]
pub use x11_human::sample_x11_human_activity;
#[cfg(target_os = "linux")]
pub use x11_overlay::X11OverlayManager;
#[cfg(target_os = "linux")]
pub use x11_window::{infer_linux_backends, X11Client};
