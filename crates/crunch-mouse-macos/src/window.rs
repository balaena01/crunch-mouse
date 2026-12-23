#![cfg(target_os = "macos")]

use std::collections::HashSet;
use std::ptr;

use crunch_mouse_core::{
    validate_dialog_inheritance, DialogInfo, DialogInheritancePolicy, EngineState,
    HumanActivitySample, MonitorInfo, PointI32, RectI32, WindowId, WindowInfo, WindowLiveness,
};

use crate::ffi::{
    cf_dict_get_bool, cf_dict_get_i64, cf_dict_get_rect, cf_dict_get_string, query_proc_bsdinfo,
    AXIsProcessTrusted, CFArrayGetCount, CFArrayGetValueAtIndex, CFDictionaryGetTypeID,
    CFGetTypeID, CGDisplayBounds, CGEventCreate, CGEventGetLocation,
    CGEventSourceSecondsSinceLastEventType, CGGetActiveDisplayList, CGMainDisplayID,
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CfOwned,
    K_CG_ANY_INPUT_EVENT_TYPE, K_CG_ERROR_SUCCESS, K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
    K_CG_NULL_WINDOW_ID, K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS, K_CG_WINDOW_LIST_OPTION_ALL,
    K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY,
};
use crate::model::{
    bsd_start_time_to_100ns, classify_mac_window_liveness, classify_macos_dialog,
    is_operable_mac_window, select_monitor_for_window, window_info_from_record, MacWindowRecord,
    MacosPermissionsStatus,
};

/// Queries live macOS TCC permission flags non-interactively (never triggers a modal prompt).
pub fn query_tcc_permissions() -> MacosPermissionsStatus {
    let accessibility_trusted = unsafe { AXIsProcessTrusted() != 0 };
    let screen_recording_granted = unsafe { CGPreflightScreenCaptureAccess() != 0 };
    MacosPermissionsStatus {
        accessibility_trusted,
        screen_recording_granted,
    }
}

/// Enumerates raw window records via `CGWindowListCopyWindowInfo` + `proc_pidinfo`.
/// Returns an empty list safely on headless CI runners without a WindowServer session.
pub fn list_raw_window_records(include_invisible: bool) -> Vec<MacWindowRecord> {
    let options = if include_invisible {
        K_CG_WINDOW_LIST_OPTION_ALL
    } else {
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS
    };
    let Some(arr) = CfOwned::from_owned(unsafe {
        CGWindowListCopyWindowInfo(options, K_CG_NULL_WINDOW_ID)
    }) else {
        return Vec::new();
    };

    let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
    if count <= 0 {
        return Vec::new();
    }

    let dict_tid = unsafe { CFDictionaryGetTypeID() };
    let mut records = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
        if item.is_null() || unsafe { CFGetTypeID(item) } != dict_tid {
            continue;
        }
        let cg_window_id = cf_dict_get_i64(item, "kCGWindowNumber")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let pid = cf_dict_get_i64(item, "kCGWindowOwnerPID")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        if cg_window_id == 0 || pid == 0 {
            continue;
        }
        let layer = cf_dict_get_i64(item, "kCGWindowLayer")
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let owner_name = cf_dict_get_string(item, "kCGWindowOwnerName").unwrap_or_default();
        let window_name = cf_dict_get_string(item, "kCGWindowName").unwrap_or_default();
        let bounds = cf_dict_get_rect(item, "kCGWindowBounds").unwrap_or_default();
        let on_screen = cf_dict_get_bool(item, "kCGWindowIsOnscreen").unwrap_or(false);

        let (process_start_time_100ns, is_elevated) = match query_proc_bsdinfo(pid) {
            Some(bsd) => (
                bsd_start_time_to_100ns(bsd.pbi_start_tvsec, bsd.pbi_start_tvusec),
                Some(bsd.pbi_uid == 0),
            ),
            None => (0, None),
        };

        records.push(MacWindowRecord {
            cg_window_id,
            pid,
            process_start_time_100ns,
            owner_name,
            window_name,
            layer,
            bounds,
            on_screen,
            is_elevated,
        });
    }
    records
}

pub fn enumerate_windows(
    include_invisible: bool,
    exclude_ids: &HashSet<u64>,
    owner_lookup: &dyn Fn(WindowId) -> Option<String>,
) -> Vec<WindowInfo> {
    list_raw_window_records(include_invisible)
        .into_iter()
        .filter(|rec| !exclude_ids.contains(&u64::from(rec.cg_window_id)))
        .filter(|rec| is_operable_mac_window(rec, include_invisible))
        .map(|rec| {
            let wid = WindowId::from_native(
                u64::from(rec.cg_window_id),
                rec.pid,
                rec.process_start_time_100ns,
            );
            window_info_from_record(&rec, owner_lookup(wid))
        })
        .collect()
}

pub fn resolve_window_id(
    window_id: WindowId,
    owner_lookup: &dyn Fn(WindowId) -> Option<String>,
) -> Option<WindowInfo> {
    let target_cg = u32::try_from(window_id.native_id()).ok()?;
    for rec in list_raw_window_records(true) {
        if rec.cg_window_id != target_cg {
            continue;
        }
        let info = window_info_from_record(&rec, owner_lookup(window_id));
        if info.window_id == window_id {
            return Some(info);
        }
    }
    None
}

pub fn is_window_alive(window_id: WindowId) -> bool {
    resolve_window_id(window_id, &|_| None).is_some()
}

pub fn window_liveness(window_id: WindowId) -> WindowLiveness {
    if !crate::ffi::has_gui_window_server_session() {
        return WindowLiveness::Unknown;
    }
    let records = list_raw_window_records(true);
    classify_mac_window_liveness(window_id, &records)
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut displays = [0u32; 16];
    let mut count = 0u32;
    let err = unsafe {
        CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count)
    };
    if err != K_CG_ERROR_SUCCESS || count == 0 {
        return Vec::new();
    }
    let main_id = unsafe { CGMainDisplayID() };
    let n = (count as usize).min(displays.len());
    let mut out = Vec::with_capacity(n);
    for &did in &displays[..n] {
        let bounds = unsafe { CGDisplayBounds(did) };
        let left = bounds.origin.x.round() as i32;
        let top = bounds.origin.y.round() as i32;
        let width = bounds.size.width.round().max(1.0) as i32;
        let height = bounds.size.height.round().max(1.0) as i32;
        let rect = RectI32::new(left, top, left + width, top + height);
        out.push(MonitorInfo {
            id: format!("CGDisplay-{did}"),
            rect,
            work_area: rect,
            dpi_x: 96,
            dpi_y: 96,
            is_primary: did == main_id,
        });
    }
    out
}

pub fn monitor_for_window(window: &WindowInfo) -> Option<MonitorInfo> {
    let monitors = list_monitors();
    select_monitor_for_window(&monitors, window)
}

pub fn discover_owned_dialogs(
    parent: &WindowInfo,
    policy: DialogInheritancePolicy,
) -> Vec<DialogInfo> {
    let mut out = Vec::new();
    for rec in list_raw_window_records(false) {
        if u64::from(rec.cg_window_id) == parent.native_id() {
            continue;
        }
        // On macOS, sheets/dialogs belong to the same PID and are on-screen layer >= 0.
        if rec.pid != parent.pid || rec.layer < 0 || !rec.on_screen {
            continue;
        }
        let info = window_info_from_record(&rec, None);
        let (kind, is_system_dialog) =
            classify_macos_dialog(&info.app_name, &info.title, info.is_elevated);
        let mut dlg = DialogInfo {
            canonical_id: info.canonical_id,
            window_id: info.window_id,
            owner_window_id: Some(parent.window_id),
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
            Ok(()) => dlg.eligible_for_inheritance = true,
            Err(err) => dlg.denial_reason = Some(err.to_string()),
        }
        out.push(dlg);
    }
    out
}

pub fn get_physical_cursor_pos() -> Option<PointI32> {
    let ev = CfOwned::from_owned(unsafe { CGEventCreate(ptr::null()) })?;
    let pt = unsafe { CGEventGetLocation(ev.as_ptr()) };
    if pt.x.is_finite() && pt.y.is_finite() {
        Some(PointI32::new(pt.x.round() as i32, pt.y.round() as i32))
    } else {
        None
    }
}

/// Returns the frontmost operable layer-0 window ID (first entry in Z-order from CGWindowList).
pub fn get_frontmost_window_id() -> Option<u64> {
    list_raw_window_records(false)
        .into_iter()
        .find(|rec| is_operable_mac_window(rec, false))
        .map(|rec| u64::from(rec.cg_window_id))
}

/// Non-blockingly samples live human activity (FR-018). With the listen-only event tap running,
/// only genuine human input moves the tick: events Crunch Mouse posted and modifier-only
/// remapper traffic are filtered out, and the tap also reports keyboard and button activity.
/// Without the tap (no Input Monitoring permission, headless, or opted out), the
/// `CGEventSourceSecondsSinceLastEventType` idle timer is used as before.
pub fn sample_macos_human_activity() -> HumanActivitySample {
    sample_with_foreground(get_frontmost_window_id())
}

pub(crate) fn sample_with_foreground(fg: Option<u64>) -> HumanActivitySample {
    let now_ms = EngineState::now_ms();
    let idle_secs = unsafe {
        CGEventSourceSecondsSinceLastEventType(
            K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
            K_CG_ANY_INPUT_EVENT_TYPE,
        )
    };
    let idle_human_ms = if idle_secs.is_finite() && idle_secs >= 0.0 {
        let idle_ms = (idle_secs * 1000.0).min(u64::MAX as f64) as u64;
        now_ms.saturating_sub(idle_ms)
    } else {
        0
    };
    let cursor_pos = get_physical_cursor_pos();
    let Some(tap) = crate::event_tap::human_event_tap() else {
        return HumanActivitySample::from_platform(
            idle_human_ms as u32,
            fg,
            cursor_pos,
            None,
            now_ms,
        );
    };
    let activity = tap.activity(idle_human_ms);
    let sample = HumanActivitySample::from_platform(
        activity.last_input_tick_ms,
        fg,
        cursor_pos,
        None,
        now_ms,
    );
    if activity.missed_events {
        // The tap was disabled for a moment: the kind of the missed input is unknown.
        sample
    } else {
        sample
            .with_keyboard_active(activity.keyboard_active)
            .with_mouse_button_active(activity.mouse_button_active)
    }
}
