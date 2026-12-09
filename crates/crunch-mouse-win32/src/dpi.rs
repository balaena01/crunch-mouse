use std::sync::Once;

use crunch_mouse_core::{MonitorInfo, RectI32};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

static DPI_INIT: Once = Once::new();

/// Enables Per-Monitor V2 DPI awareness once per process so all Win32 rects are physical pixels.
pub fn init_dpi_awareness() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

/// Returns effective DPI for a window (defaults to 96 if unavailable).
pub fn window_dpi(hwnd: HWND) -> u32 {
    init_dpi_awareness();
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        96
    } else {
        dpi
    }
}

/// Returns DPI `(dpi_x, dpi_y)` for an `HMONITOR`.
pub fn monitor_dpi(hmonitor: HMONITOR) -> (u32, u32) {
    init_dpi_awareness();
    let mut x = 96u32;
    let mut y = 96u32;
    let res = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    if res.is_ok() && x > 0 && y > 0 {
        (x, y)
    } else {
        (96, 96)
    }
}

/// Enumerates all attached display monitors with physical rects and DPI.
pub fn list_monitors() -> Vec<MonitorInfo> {
    init_dpi_awareness();
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let ptr = &mut monitors as *mut Vec<MonitorInfo>;
    unsafe {
        let _ = EnumDisplayMonitors(HDC::default(), None, Some(enum_monitor_proc), LPARAM(ptr as isize));
    }
    monitors
}

/// Finds the monitor containing (or nearest to) the given window.
pub fn monitor_for_window(hwnd: HWND) -> Option<MonitorInfo> {
    init_dpi_awareness();
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return None;
    }
    monitor_info_from_handle(hmon)
}

pub fn monitor_info_from_handle(hmonitor: HMONITOR) -> Option<MonitorInfo> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo) };
    if !ok.as_bool() {
        return None;
    }
    let name_len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let id = String::from_utf16_lossy(&info.szDevice[..name_len]);
    let (dpi_x, dpi_y) = monitor_dpi(hmonitor);
    let r = info.monitorInfo.rcMonitor;
    let w = info.monitorInfo.rcWork;
    Some(MonitorInfo {
        id,
        rect: RectI32::new(r.left, r.top, r.right, r.bottom),
        work_area: RectI32::new(w.left, w.top, w.right, w.bottom),
        dpi_x,
        dpi_y,
        is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
    })
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
    if let Some(info) = monitor_info_from_handle(hmonitor) {
        list.push(info);
    }
    BOOL(1)
}
