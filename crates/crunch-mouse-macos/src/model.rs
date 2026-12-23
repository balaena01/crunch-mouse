use crunch_mouse_core::{
    BackendKind, CaptureTarget, DialogKind, MonitorInfo, PointI32, RectI32, WindowId, WindowInfo,
    WindowLiveness,
};
pub use crunch_mouse_runtime::image_ops::decode_png_to_rgba;
use serde::{Deserialize, Serialize};

/// Summary of macOS Transparency, Consent, and Control (TCC) permissions relevant to crunch-mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MacosPermissionsStatus {
    /// Granted via System Settings -> Privacy & Security -> Accessibility (`AXIsProcessTrusted`).
    pub accessibility_trusted: bool,
    /// Granted via System Settings -> Privacy & Security -> Screen & System Audio Recording
    /// (`CGPreflightScreenCaptureAccess`).
    pub screen_recording_granted: bool,
}

impl MacosPermissionsStatus {
    /// Returns actionable human-readable guidance for any missing TCC permissions.
    pub fn missing_permission_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.accessibility_trusted {
            notes.push(
                "macOS Accessibility permission is not granted (AXIsProcessTrusted=false). Enable this app/terminal in System Settings -> Privacy & Security -> Accessibility to use AXUIElement UI tree & element actions.".into(),
            );
        }
        if !self.screen_recording_granted {
            notes.push(
                "macOS Screen Recording permission is not granted (CGPreflightScreenCaptureAccess=false). Enable this app/terminal in System Settings -> Privacy & Security -> Screen & System Audio Recording to capture windows and read window titles.".into(),
            );
        }
        notes
    }
}

/// Portable raw record extracted from `CGWindowListCopyWindowInfo` + `proc_pidinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacWindowRecord {
    pub cg_window_id: u32,
    pub pid: u32,
    pub process_start_time_100ns: u64,
    pub owner_name: String,
    pub window_name: String,
    pub layer: i32,
    pub bounds: RectI32,
    pub on_screen: bool,
    pub is_elevated: Option<bool>,
}

/// Converts BSD process start time `(tv_sec, tv_usec)` into 100ns ticks matching `WindowId`.
pub fn bsd_start_time_to_100ns(tv_sec: u64, tv_usec: u64) -> u64 {
    tv_sec
        .saturating_mul(10_000_000)
        .saturating_add(tv_usec.saturating_mul(10))
}

/// Converts a `MacWindowRecord` into a canonical `WindowInfo` with `mac:<hex>:<pid>:<start>` ID.
pub fn window_info_from_record(
    rec: &MacWindowRecord,
    owner_agent: Option<String>,
) -> WindowInfo {
    let window_id = WindowId::from_native(
        u64::from(rec.cg_window_id),
        rec.pid,
        rec.process_start_time_100ns,
    );
    let app_name = if !rec.owner_name.is_empty() {
        rec.owner_name.clone()
    } else {
        format!("pid-{}", rec.pid)
    };
    let available_backends = infer_macos_backends(&app_name);
    WindowInfo {
        canonical_id: window_id.canonical_with_prefix("mac"),
        window_id,
        hwnd: u64::from(rec.cg_window_id),
        pid: rec.pid,
        process_start_time_100ns: rec.process_start_time_100ns,
        app_name,
        title: rec.window_name.clone(),
        class_name: format!("CGWindowLayer:{}", rec.layer),
        window_rect: rec.bounds,
        client_rect: rec.bounds,
        dpi: 96,
        visible: rec.on_screen,
        minimized: !rec.on_screen && !rec.bounds.is_empty(),
        owner_agent,
        available_backends,
        is_elevated: rec.is_elevated,
    }
}

/// Classifies macOS window liveness from a snapshot of raw `CGWindowListCopyWindowInfo` records.
///
/// Fails closed to `WindowLiveness::Unknown` when `records` is empty or when the matching
/// `(cg_window_id, pid)` entry could not resolve its process start time (`process_start_time_100ns == 0`,
/// e.g. `query_proc_bsdinfo` failed with EPERM), so transient start-time lookup failures never
/// falsely report a live window as `Closed`.
pub fn classify_mac_window_liveness(
    window_id: WindowId,
    records: &[MacWindowRecord],
) -> WindowLiveness {
    let Ok(target_cg) = u32::try_from(window_id.native_id()) else {
        return WindowLiveness::Closed;
    };
    if records.is_empty() {
        return WindowLiveness::Unknown;
    }
    let mut saw_unverified_start_time = false;
    for rec in records {
        if rec.cg_window_id != target_cg {
            continue;
        }
        let info = window_info_from_record(rec, None);
        if info.window_id == window_id {
            return WindowLiveness::Alive;
        }
        if rec.pid == window_id.pid && rec.process_start_time_100ns == 0 {
            saw_unverified_start_time = true;
        }
    }
    if saw_unverified_start_time {
        WindowLiveness::Unknown
    } else {
        WindowLiveness::Closed
    }
}

/// Filters raw macOS window records for operable standard application windows (`layer == 0`).
pub fn is_operable_mac_window(rec: &MacWindowRecord, include_invisible: bool) -> bool {
    if rec.cg_window_id == 0 || rec.pid == 0 {
        return false;
    }
    if !include_invisible {
        // Normal user app windows live on CGWindowLayer 0 (skip Dock/MenuBar/Wallpaper/Desktop).
        if rec.layer != 0 {
            return false;
        }
        if !rec.on_screen {
            return false;
        }
        if rec.bounds.width() <= 1 || rec.bounds.height() <= 1 {
            return false;
        }
    }
    true
}

/// Infers non-interfering `STRICT_ISOLATED` backends available on macOS for `app_name`.
pub fn infer_macos_backends(app_name: &str) -> Vec<BackendKind> {
    let lower = app_name.to_ascii_lowercase();
    let mut backends = Vec::new();
    if lower.contains("chrome")
        || lower.contains("chromium")
        || lower.contains("edge")
        || lower.contains("code")
        || lower.contains("electron")
    {
        backends.push(BackendKind::Cdp);
    }
    backends.push(BackendKind::MacAx);
    backends.push(BackendKind::AppAdapter);
    backends
}

/// Encodes an `AXUIElement` tree path (`pid` + 0-based child index path) as `macax:<pid>|<p0.p1...>`.
pub fn encode_ax_element_id(pid: u32, path: &[usize]) -> String {
    if path.is_empty() {
        format!("macax:{pid}|root")
    } else {
        let joined: Vec<String> = path.iter().map(ToString::to_string).collect();
        format!("macax:{pid}|{}", joined.join("."))
    }
}

/// Decodes a `macax:<pid>|<path>` element ID into `(pid, child_indices)`.
pub fn decode_ax_element_id(element_id: &str) -> Option<(u32, Vec<usize>)> {
    let rest = element_id.strip_prefix("macax:")?;
    let (pid_str, path_str) = rest.split_once('|')?;
    let pid: u32 = pid_str.parse().ok()?;
    if pid == 0 {
        return None;
    }
    if path_str == "root" {
        return Some((pid, Vec::new()));
    }
    let mut indices = Vec::new();
    for seg in path_str.split('.') {
        if indices.len() == 25 || !seg.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        indices.push(seg.parse::<usize>().ok()?);
    }
    Some((pid, indices))
}

/// Map only controls with documented toggle semantics. Other numeric values are not states.
pub fn ax_toggle_state(role: &str, value: i64) -> Option<&'static str> {
    if !matches!(role, "AXCheckBox" | "AXSwitch" | "AXRadioButton") {
        return None;
    }
    match value {
        0 => Some("off"),
        1 => Some("on"),
        2 => Some("indeterminate"),
        _ => None,
    }
}

/// Detects macOS Accessibility password / secure-text roles (FR-029 redaction).
pub fn is_macos_password_role(role: &str, subrole: Option<&str>) -> bool {
    let r = role.to_ascii_lowercase();
    if r == "axsecuretextfield" || r.contains("securetext") {
        return true;
    }
    subrole.is_some_and(|sr| {
        let s = sr.to_ascii_lowercase();
        s == "axsecuretextfield" || s.contains("securetext")
    })
}

/// Selects the monitor containing (or nearest to) `window` from `monitors`.
pub fn select_monitor_for_window(
    monitors: &[MonitorInfo],
    window: &WindowInfo,
) -> Option<MonitorInfo> {
    if monitors.is_empty() {
        return None;
    }
    let center = PointI32::new(
        window.window_rect.left + window.window_rect.width() / 2,
        window.window_rect.top + window.window_rect.height() / 2,
    );
    monitors
        .iter()
        .find(|m| m.rect.contains(center))
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
        .cloned()
}

/// Classifies a macOS owned window/sheet/dialog for FR-015 inheritance validation.
pub fn classify_macos_dialog(
    app_name: &str,
    title: &str,
    is_elevated: Option<bool>,
) -> (DialogKind, bool) {
    let lower_app = app_name.to_ascii_lowercase();
    let lower_title = title.to_ascii_lowercase();
    if is_elevated == Some(true)
        || matches!(
            lower_app.as_str(),
            "securityagent"
                | "loginwindow"
                | "coreservicesuiagent"
                | "usernotificationcenter"
                | "authorizationhost"
        )
    {
        return (DialogKind::ElevatedOrSystem, true);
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
    if lower_title.contains("confirm") || title.contains("確認") {
        return (DialogKind::ConfirmDialog, false);
    }
    (DialogKind::OwnedWindow, false)
}

/// Builds arguments for macOS `/usr/sbin/screencapture` (uses ScreenCaptureKit internally on
/// macOS 12–15+, avoiding the removed `CGWindowListCreateImage` API).
pub fn build_screencapture_args(
    window: Option<&WindowInfo>,
    target: &CaptureTarget,
    monitor: Option<&MonitorInfo>,
    out_path: &str,
) -> Result<Vec<String>, String> {
    match target {
        CaptureTarget::Window | CaptureTarget::Client | CaptureTarget::SubRect { .. } => {
            let win = window.ok_or_else(|| "window capture requires window_id".to_string())?;
            let cg_id = u32::try_from(win.native_id())
                .map_err(|_| "invalid CGWindowID".to_string())?;
            if cg_id == 0 {
                return Err("CGWindowID must be non-zero".into());
            }
            // -l <windowid>: capture specific window even if occluded
            // -o: omit window drop shadow so pixel bounds match CGWindowBounds
            // -x: mute capture sound
            Ok(vec![
                "-l".into(),
                cg_id.to_string(),
                "-o".into(),
                "-x".into(),
                "-t".into(),
                "png".into(),
                out_path.into(),
            ])
        }
        CaptureTarget::Desktop => Ok(vec![
            "-x".into(),
            "-t".into(),
            "png".into(),
            out_path.into(),
        ]),
        CaptureTarget::Monitor { .. } => {
            let mon = monitor.ok_or_else(|| "requested monitor not found".to_string())?;
            let rect_arg = format!(
                "{},{},{},{}",
                mon.rect.left,
                mon.rect.top,
                mon.rect.width().max(1),
                mon.rect.height().max(1)
            );
            Ok(vec![
                "-R".into(),
                rect_arg,
                "-x".into(),
                "-t".into(),
                "png".into(),
                out_path.into(),
            ])
        }
        CaptureTarget::UiElement { .. } => Err(
            "Resolve the AX bounds before capture / 取得前にAX要素の範囲を確認してください".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crunch_mouse_runtime::{encode_png, RgbaImage};

    #[test]
    fn builds_and_parses_macos_window_ids_and_detects_reuse() {
        let start_100ns = bsd_start_time_to_100ns(1_700_000_000, 123_456);
        assert_eq!(start_100ns, 17_000_000_001_234_560);

        let rec = MacWindowRecord {
            cg_window_id: 0x04a2,
            pid: 5120,
            process_start_time_100ns: start_100ns,
            owner_name: "Visual Studio Code".into(),
            window_name: "main.rs".into(),
            layer: 0,
            bounds: RectI32::new(100, 50, 1380, 850),
            on_screen: true,
            is_elevated: Some(false),
        };
        assert!(is_operable_mac_window(&rec, false));

        let info = window_info_from_record(&rec, None);
        assert_eq!(info.canonical_id, "mac:4a2:5120:17000000001234560");
        assert!(info.available_backends.contains(&BackendKind::Cdp));
        assert!(info.available_backends.contains(&BackendKind::MacAx));
        assert!(info.available_backends.contains(&BackendKind::AppAdapter));
        assert!(!info.available_backends.contains(&BackendKind::QuartzEvent));

        let parsed: WindowId = info.canonical_id.parse().expect("parse mac: window id");
        assert_eq!(parsed, info.window_id);
        let reused = WindowId::from_native(u64::from(rec.cg_window_id), rec.pid, start_100ns + 1);
        assert_ne!(parsed, reused);
    }

    #[test]
    fn filters_non_zero_layer_and_offscreen_windows_by_default() {
        let mut menubar = MacWindowRecord {
            cg_window_id: 10,
            pid: 100,
            process_start_time_100ns: 1,
            owner_name: "Window Server".into(),
            window_name: "Menubar".into(),
            layer: 25,
            bounds: RectI32::new(0, 0, 1920, 24),
            on_screen: true,
            is_elevated: Some(true),
        };
        assert!(!is_operable_mac_window(&menubar, false));
        assert!(is_operable_mac_window(&menubar, true));

        menubar.layer = 0;
        menubar.on_screen = false;
        assert!(!is_operable_mac_window(&menubar, false));
    }

    #[test]
    fn encodes_decodes_ax_ids_and_detects_secure_text_roles() {
        let root_id = encode_ax_element_id(4242, &[]);
        assert_eq!(root_id, "macax:4242|root");
        assert_eq!(decode_ax_element_id(&root_id), Some((4242, vec![])));

        let child_id = encode_ax_element_id(4242, &[0, 3, 1]);
        assert_eq!(child_id, "macax:4242|0.3.1");
        assert_eq!(decode_ax_element_id(&child_id), Some((4242, vec![0, 3, 1])));

        assert_eq!(decode_ax_element_id("macax:0|root"), None);
        assert_eq!(decode_ax_element_id("uia:0"), None);

        assert!(is_macos_password_role("AXSecureTextField", None));
        assert!(is_macos_password_role("AXTextField", Some("AXSecureTextField")));
        assert!(!is_macos_password_role("AXButton", None));
    }

    #[test]
    fn formats_tcc_permission_guidance_and_classifies_security_dialogs() {
        let denied = MacosPermissionsStatus {
            accessibility_trusted: false,
            screen_recording_granted: false,
        };
        let notes = denied.missing_permission_notes();
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("Accessibility"));
        assert!(notes[1].contains("Screen Recording"));

        let granted = MacosPermissionsStatus {
            accessibility_trusted: true,
            screen_recording_granted: true,
        };
        assert!(granted.missing_permission_notes().is_empty());

        let (kind, is_sys) = classify_macos_dialog("SecurityAgent", "Authenticate", Some(false));
        assert_eq!(kind, DialogKind::ElevatedOrSystem);
        assert!(is_sys);
    }

    #[test]
    fn ax_toggle_states_and_bounded_paths_are_unambiguous() {
        assert_eq!(ax_toggle_state("AXCheckBox", 2), Some("indeterminate"));
        assert_eq!(ax_toggle_state("AXSwitch", 1), Some("on"));
        assert_eq!(ax_toggle_state("AXRadioButton", 0), Some("off"));
        assert_eq!(ax_toggle_state("AXSlider", 1), None);
        assert_eq!(ax_toggle_state("AXSwitch", 99), None);
        assert!(decode_ax_element_id("macax:42|+1").is_none());
        assert!(decode_ax_element_id(&encode_ax_element_id(42, &[0; 26])).is_none());
        assert_eq!(
            decode_ax_element_id(&encode_ax_element_id(42, &[1; 25]))
                .unwrap()
                .1
                .len(),
            25
        );
    }

    #[test]
    fn selects_monitor_builds_screencapture_args_and_decodes_png() {
        let monitors = vec![
            MonitorInfo {
                id: "CGDisplay-1".into(),
                rect: RectI32::new(0, 0, 1440, 900),
                work_area: RectI32::new(0, 0, 1440, 900),
                dpi_x: 144,
                dpi_y: 144,
                is_primary: true,
            },
            MonitorInfo {
                id: "CGDisplay-2".into(),
                rect: RectI32::new(1440, 0, 3360, 1080),
                work_area: RectI32::new(1440, 0, 3360, 1080),
                dpi_x: 96,
                dpi_y: 96,
                is_primary: false,
            },
        ];
        let rec = MacWindowRecord {
            cg_window_id: 777,
            pid: 300,
            process_start_time_100ns: 99,
            owner_name: "Safari".into(),
            window_name: "Docs".into(),
            layer: 0,
            bounds: RectI32::new(1600, 100, 2400, 700),
            on_screen: true,
            is_elevated: Some(false),
        };
        let win = window_info_from_record(&rec, None);
        let mon = select_monitor_for_window(&monitors, &win).unwrap();
        assert_eq!(mon.id, "CGDisplay-2");

        let args = build_screencapture_args(
            Some(&win),
            &CaptureTarget::Window,
            None,
            "/tmp/test.png",
        )
        .unwrap();
        assert_eq!(args, vec!["-l", "777", "-o", "-x", "-t", "png", "/tmp/test.png"]);

        let src = RgbaImage {
            width: 4,
            height: 2,
            data: [12, 34, 56, 255].repeat(8),
        };
        let encoded = encode_png(&src).unwrap();
        let decoded = decode_png_to_rgba(&encoded).unwrap();
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 2);
        assert_eq!(decoded.data, src.data);
    }

    #[test]
    fn mac_window_liveness_returns_unknown_when_process_start_time_lookup_fails() {
        let wid = WindowId::from_native(777, 300, 123_456_789);
        let base = MacWindowRecord {
            cg_window_id: 777,
            pid: 300,
            process_start_time_100ns: 123_456_789,
            owner_name: "Safari".into(),
            window_name: "Docs".into(),
            layer: 0,
            bounds: RectI32::new(0, 0, 800, 600),
            on_screen: true,
            is_elevated: Some(false),
        };
        assert_eq!(classify_mac_window_liveness(wid, &[]), WindowLiveness::Unknown);
        assert_eq!(
            classify_mac_window_liveness(wid, std::slice::from_ref(&base)),
            WindowLiveness::Alive
        );

        // `query_proc_bsdinfo` failure sets `process_start_time_100ns = 0`: must be Unknown, not Closed.
        let mut failed_start = base.clone();
        failed_start.process_start_time_100ns = 0;
        failed_start.is_elevated = None;
        assert_eq!(
            classify_mac_window_liveness(wid, &[failed_start]),
            WindowLiveness::Unknown
        );

        // Verified different non-zero start time (PID reuse) or different PID -> Closed.
        let mut reused_pid = base.clone();
        reused_pid.process_start_time_100ns = 999_999_999;
        assert_eq!(
            classify_mac_window_liveness(wid, &[reused_pid]),
            WindowLiveness::Closed
        );

        let mut other_pid = base.clone();
        other_pid.pid = 301;
        other_pid.process_start_time_100ns = 0;
        assert_eq!(
            classify_mac_window_liveness(wid, &[other_pid]),
            WindowLiveness::Closed
        );

        // Absent CGWindowID in non-empty list -> Closed.
        let mut other_win = base;
        other_win.cg_window_id = 778;
        assert_eq!(
            classify_mac_window_liveness(wid, &[other_win]),
            WindowLiveness::Closed
        );
    }
}
