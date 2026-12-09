pub mod app_adapter;
pub mod capture;
pub mod capture_pool;
pub mod cdp;
pub mod dialog;
pub mod dpi;
pub mod hotkey;
pub mod human_monitor;
pub mod lean_kernel;
pub mod overlay;
pub mod runtime;
pub mod test_app;
pub mod uia;
pub mod win32_input;
pub mod window_discovery;

pub use app_adapter::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
pub use capture::{capture_target, CaptureOptions};
pub use capture_pool::WgcSessionPool;
pub use cdp::{validate_loopback_host, CdpBackend, CdpEndpointConfig};
pub use dialog::discover_owned_dialogs;
pub use dpi::{init_dpi_awareness, list_monitors, monitor_for_window, window_dpi};
pub use hotkey::{
    clear_ctrl_c_handler, install_ctrl_c_handler, EmergencyStopHotkey, HotkeyConfig,
};
pub use human_monitor::{sample_human_activity, HumanPriorityMonitor};
pub use lean_kernel::{build_kernel_gate, discover_kernel_binary, LeanKernelGate};
pub use overlay::{OverlayManager, OverlayStats};
pub use runtime::{RuntimeConfig, Win32Runtime};
pub use test_app::{TestAppSnapshot, TestOccluderWindow, TestOwnedDialog, TestWin32App};
pub use uia::UiAutomationBackend;
pub use win32_input::Win32MessageBackend;
pub use window_discovery::{
    enumerate_windows, get_foreground_hwnd, get_physical_cursor_pos,
    get_process_start_time_100ns, hwnd_to_u64, is_point_occluded_for_window,
    measure_process_cpu_percent, resolve_window_id, u64_to_hwnd, window_info_from_hwnd,
};
