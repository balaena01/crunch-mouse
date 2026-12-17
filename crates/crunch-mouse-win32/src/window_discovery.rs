use std::collections::HashSet;
use std::ffi::c_void;
use std::path::Path;

use crunch_mouse_core::{BackendKind, PointI32, RectI32, WindowId, WindowInfo};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetClientRect, GetCursorPos, GetForegroundWindow, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE, GW_HWNDPREV,
    WS_EX_TOOLWINDOW,
};

use crate::dpi::{init_dpi_awareness, window_dpi};

/// Converts an `HWND` to a portable `u64`.
#[inline]
pub fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

/// Converts a `u64` back into a Win32 `HWND`.
#[inline]
pub fn u64_to_hwnd(raw: u64) -> HWND {
    HWND(raw as usize as *mut c_void)
}

/// Returns current physical mouse cursor position in desktop-absolute pixels.
pub fn get_physical_cursor_pos() -> PointI32 {
    init_dpi_awareness();
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        PointI32::new(pt.x, pt.y)
    } else {
        PointI32::default()
    }
}

/// Returns current foreground window handle as `u64` (0 if none).
pub fn get_foreground_hwnd() -> u64 {
    let hwnd = unsafe { GetForegroundWindow() };
    hwnd_to_u64(hwnd)
}

/// Queries process creation time in 100ns ticks since 1601-01-01 (FILETIME).
pub fn get_process_start_time_100ns(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return 0;
    };
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    if ok.is_ok() {
        ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64)
    } else {
        0
    }
}

/// Queries executable basename (e.g. `notepad.exe`) for a PID.
pub fn get_process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return format!("pid-{pid}");
    };
    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    };
    let _ = unsafe { CloseHandle(handle) };
    if ok.is_ok() && len > 0 {
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&full)
            .to_string()
    } else {
        format!("pid-{pid}")
    }
}

/// Best-effort check whether a process runs elevated (returns `None` if inaccessible).
pub fn is_process_elevated(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut token = HANDLE::default();
    let tok_ok = unsafe { OpenProcessToken(handle, TOKEN_QUERY, &mut token) };
    let _ = unsafe { CloseHandle(handle) };
    if tok_ok.is_err() {
        return None;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    let info_ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    if info_ok.is_ok() {
        Some(elevation.TokenIsElevated != 0)
    } else {
        None
    }
}

pub fn get_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

pub fn get_window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let copied = unsafe { GetClassNameW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

/// Queries the visible DWM extended frame bounds (`DWMWA_EXTENDED_FRAME_BOUNDS`),
/// excluding Windows 10/11's invisible resize borders (typically 7px on left/right/bottom).
pub fn get_dwm_extended_frame_bounds(hwnd: HWND) -> Option<RectI32> {
    let mut r = RECT::default();
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if res.is_ok() {
        let rect = RectI32::new(r.left, r.top, r.right, r.bottom);
        if !rect.is_empty() {
            return Some(rect);
        }
    }
    None
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

pub fn get_window_rects(hwnd: HWND) -> (RectI32, RectI32) {
    let mut wr = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
    let window_rect = RectI32::new(wr.left, wr.top, wr.right, wr.bottom);

    let mut cr = RECT::default();
    let mut client_rect = RectI32::default();
    if unsafe { GetClientRect(hwnd, &mut cr) }.is_ok() {
        let mut tl = POINT {
            x: cr.left,
            y: cr.top,
        };
        let mut br = POINT {
            x: cr.right,
            y: cr.bottom,
        };
        let _ = unsafe { ClientToScreen(hwnd, &mut tl) };
        let _ = unsafe { ClientToScreen(hwnd, &mut br) };
        client_rect = RectI32::new(tl.x, tl.y, br.x, br.y);
    }
    (window_rect, client_rect)
}

/// Estimates available non-interfering input backends for a window based on its app/class.
pub fn infer_available_backends(app_name: &str, class_name: &str) -> Vec<BackendKind> {
    let lower_app = app_name.to_ascii_lowercase();
    let mut backends = Vec::new();
    // UI Automation works across Win32, WPF, WinUI 3, Electron, Chrome, Edge, Explorer, Notepad.
    backends.push(BackendKind::UiAutomation);
    // Win32 Message backend works broadly on classic Win32 and partially on modern frameworks.
    backends.push(BackendKind::Win32Message);
    // Mark CDP seam for Chromium-based browsers / Electron apps (Phase 4 adapter).
    if lower_app.contains("chrome")
        || lower_app.contains("msedge")
        || lower_app.contains("code.exe")
        || class_name.starts_with("Chrome_WidgetWin")
    {
        backends.push(BackendKind::Cdp);
    }
    backends
}

/// Builds a `WindowInfo` snapshot for an existing `HWND`.
pub fn window_info_from_hwnd<F>(hwnd: HWND, owner_lookup: &F) -> Option<WindowInfo>
where
    F: Fn(WindowId) -> Option<String>,
{
    init_dpi_awareness();
    if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
        return None;
    }
    let mut pid = 0u32;
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let start_time = get_process_start_time_100ns(pid);
    let raw_hwnd = hwnd_to_u64(hwnd);
    let window_id = WindowId::new(raw_hwnd, pid, start_time);
    let app_name = get_process_exe_name(pid);
    let title = get_window_title(hwnd);
    let class_name = get_window_class_name(hwnd);
    let (window_rect, client_rect) = get_window_rects(hwnd);
    let dpi = window_dpi(hwnd);
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool() && !is_window_cloaked(hwnd);
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let owner_agent = owner_lookup(window_id);
    let available_backends = infer_available_backends(&app_name, &class_name);
    let is_elevated = is_process_elevated(pid);

    Some(WindowInfo {
        canonical_id: window_id.canonical(),
        window_id,
        hwnd: raw_hwnd,
        pid,
        process_start_time_100ns: start_time,
        app_name,
        title,
        class_name,
        window_rect,
        client_rect,
        dpi,
        visible,
        minimized,
        owner_agent,
        available_backends,
        is_elevated,
    })
}

/// Resolves a `WindowId`, strictly verifying HWND + PID + process creation time to prevent HWND-reuse bugs (FR-013).
pub fn resolve_window_id<F>(id: WindowId, owner_lookup: &F) -> Option<WindowInfo>
where
    F: Fn(WindowId) -> Option<String>,
{
    let hwnd = u64_to_hwnd(id.hwnd);
    let info = window_info_from_hwnd(hwnd, owner_lookup)?;
    if info.window_id == id {
        Some(info)
    } else {
        None
    }
}

/// Enumerates operable top-level windows (FR-013).
pub fn enumerate_windows<F>(
    include_invisible: bool,
    exclude_hwnds: &HashSet<u64>,
    owner_lookup: &F,
) -> Vec<WindowInfo>
where
    F: Fn(WindowId) -> Option<String>,
{
    init_dpi_awareness();
    let mut hwnds: Vec<HWND> = Vec::new();
    let ptr = &mut hwnds as *mut Vec<HWND>;
    unsafe {
        let _ = EnumWindows(Some(enum_windows_proc), LPARAM(ptr as isize));
    }

    let mut result = Vec::new();
    for hwnd in hwnds {
        let raw = hwnd_to_u64(hwnd);
        if exclude_hwnds.contains(&raw) {
            continue;
        }
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        if !include_invisible && (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            continue;
        }
        let Some(info) = window_info_from_hwnd(hwnd, owner_lookup) else {
            continue;
        };
        if info.class_name == "CrunchMouseOverlayClass" {
            continue;
        }
        if !include_invisible {
            if !info.visible && !info.minimized {
                continue;
            }
            if info.title.is_empty() && !info.minimized {
                continue;
            }
            if info.window_rect.is_empty() && !info.minimized {
                continue;
            }
        }
        result.push(info);
    }
    result
}

/// Checks if `desktop_pt` on `target_hwnd` is occluded by any visible top-level window above it in Z-order.
///
/// Ignores `ignored_hwnds` (such as crunch-mouse virtual cursor overlays).
/// Used by FR-003 to hide virtual cursors when the target window is covered.
pub fn is_point_occluded_for_window(
    target_hwnd: HWND,
    desktop_pt: PointI32,
    ignored_hwnds: &HashSet<u64>,
) -> bool {
    if target_hwnd.0.is_null() || !unsafe { IsWindow(target_hwnd) }.as_bool() {
        return true;
    }
    if !unsafe { IsWindowVisible(target_hwnd) }.as_bool()
        || unsafe { IsIconic(target_hwnd) }.as_bool()
        || is_window_cloaked(target_hwnd)
    {
        return true;
    }

    let mut prev = unsafe { GetWindow(target_hwnd, GW_HWNDPREV) };
    let mut safety = 0usize;
    while let Ok(cur) = prev {
        if cur.0.is_null() || safety > 2048 {
            break;
        }
        safety += 1;
        let raw = hwnd_to_u64(cur);
        if !ignored_hwnds.contains(&raw)
            && unsafe { IsWindowVisible(cur) }.as_bool()
            && !unsafe { IsIconic(cur) }.as_bool()
            && !is_window_cloaked(cur)
        {
            let class = get_window_class_name(cur);
            if class != "CrunchMouseOverlayClass" {
                let mut r = RECT::default();
                if unsafe { GetWindowRect(cur, &mut r) }.is_ok() {
                    let rect = RectI32::new(r.left, r.top, r.right, r.bottom);
                    if !rect.is_empty() && rect.contains(desktop_pt) {
                        return true;
                    }
                }
            }
        }
        prev = unsafe { GetWindow(cur, GW_HWNDPREV) };
    }
    false
}

/// Measures current process total CPU utilization (%) over `duration` using `GetProcessTimes`.
pub fn measure_process_cpu_percent(duration: std::time::Duration) -> f64 {
    fn cpu_100ns() -> u64 {
        let mut c = FILETIME::default();
        let mut e = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok.is_err() {
            return 0;
        }
        let kt = ((k.dwHighDateTime as u64) << 32) | (k.dwLowDateTime as u64);
        let ut = ((u.dwHighDateTime as u64) << 32) | (u.dwLowDateTime as u64);
        kt + ut
    }

    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let t0 = std::time::Instant::now();
    let c0 = cpu_100ns();
    std::thread::sleep(duration);
    let c1 = cpu_100ns();
    let wall_100ns = t0.elapsed().as_secs_f64() * 10_000_000.0;
    if wall_100ns <= 0.0 {
        return 0.0;
    }
    ((c1.saturating_sub(c0) as f64) / (wall_100ns * logical_cpus)) * 100.0
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    list.push(hwnd);
    BOOL(1)
}
