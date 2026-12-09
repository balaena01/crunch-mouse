use crunch_mouse_core::{
    validate_dialog_inheritance, DialogInfo, DialogInheritancePolicy, DialogKind, WindowId,
    WindowInfo,
};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongPtrW, IsWindowVisible, GWL_STYLE, GW_OWNER, WS_POPUP,
};

use crate::window_discovery::{
    get_window_class_name, hwnd_to_u64, is_window_cloaked, u64_to_hwnd, window_info_from_hwnd,
};

/// Discovers visible owned dialogs / popups / error windows spawned by `parent` (FR-015).
///
/// Classifies each dialog and evaluates whether it is eligible for automatic
/// permission inheritance under `policy` (elevated and system dialogs are NEVER eligible).
pub fn discover_owned_dialogs(
    parent: &WindowInfo,
    policy: DialogInheritancePolicy,
) -> Vec<DialogInfo> {
    let parent_hwnd = u64_to_hwnd(parent.hwnd);
    let mut hwnds: Vec<HWND> = Vec::new();
    let ptr = &mut hwnds as *mut Vec<HWND>;
    unsafe {
        let _ = EnumWindows(Some(enum_dialog_proc), LPARAM(ptr as isize));
    }

    let mut out = Vec::new();
    for hwnd in hwnds {
        let raw = hwnd_to_u64(hwnd);
        if raw == parent.hwnd {
            continue;
        }
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || is_window_cloaked(hwnd) {
            continue;
        }
        let owner_hwnd = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or_default();
        let owner_raw = hwnd_to_u64(owner_hwnd);
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        let is_popup = (style & WS_POPUP.0) != 0;

        let Some(info) = window_info_from_hwnd(hwnd, &|_| None) else {
            continue;
        };
        if info.class_name == "CrunchMouseOverlayClass" {
            continue;
        }

        let owned_by_parent = owner_hwnd == parent_hwnd && !owner_hwnd.0.is_null();
        let same_pid_dialog = info.pid == parent.pid
            && (info.class_name == "#32770" || info.class_name == "#32768" || is_popup);

        if !owned_by_parent && !same_pid_dialog {
            continue;
        }

        let owner_window_id: Option<WindowId> = if owned_by_parent {
            Some(parent.window_id)
        } else if owner_raw != 0 {
            window_info_from_hwnd(owner_hwnd, &|_| None).map(|w| w.window_id)
        } else {
            None
        };

        let (kind, is_system_dialog) = classify_dialog(
            &info.app_name,
            &info.title,
            &info.class_name,
            info.is_elevated,
        );

        let mut dlg = DialogInfo {
            canonical_id: info.window_id.canonical(),
            window_id: info.window_id,
            owner_window_id,
            pid: info.pid,
            app_name: info.app_name,
            title: info.title,
            class_name: info.class_name,
            kind,
            is_elevated: info.is_elevated,
            is_system_dialog,
            eligible_for_inheritance: false,
            denial_reason: None,
        };

        match validate_dialog_inheritance(policy, parent.window_id, &dlg) {
            Ok(()) => {
                dlg.eligible_for_inheritance = true;
            }
            Err(err) => {
                dlg.eligible_for_inheritance = false;
                dlg.denial_reason = Some(err.to_string());
            }
        }
        out.push(dlg);
    }
    out
}

fn classify_dialog(
    app_name: &str,
    title: &str,
    class_name: &str,
    is_elevated: Option<bool>,
) -> (DialogKind, bool) {
    let lower_app = app_name.to_ascii_lowercase();
    let lower_title = title.to_ascii_lowercase();

    if is_elevated == Some(true)
        || matches!(
            lower_app.as_str(),
            "consent.exe"
                | "credentialuibroker.exe"
                | "lsass.exe"
                | "winlogon.exe"
                | "smartscreen.exe"
        )
    {
        return (DialogKind::ElevatedOrSystem, true);
    }

    if class_name == "#32768" {
        return (DialogKind::PopupMenu, false);
    }
    if lower_title.contains("open")
        || lower_title.contains("save")
        || title.contains("開く")
        || title.contains("保存")
    {
        return (DialogKind::FileDialog, false);
    }
    if lower_title.contains("error")
        || lower_title.contains("warning")
        || title.contains("エラー")
        || title.contains("警告")
    {
        return (DialogKind::ErrorDialog, false);
    }
    if class_name == "#32770"
        || lower_title.contains("confirm")
        || title.contains("確認")
    {
        return (DialogKind::ConfirmDialog, false);
    }
    (DialogKind::OwnedWindow, false)
}

/// Helper checking if an HWND is a standard Win32 dialog (`#32770`).
pub fn is_dialog_class(hwnd: HWND) -> bool {
    get_window_class_name(hwnd) == "#32770"
}

unsafe extern "system" fn enum_dialog_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    list.push(hwnd);
    BOOL(1)
}
