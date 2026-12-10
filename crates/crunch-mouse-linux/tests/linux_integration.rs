#![cfg(target_os = "linux")]

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    BackendKind, CaptureStatus, CaptureTarget, CoreError, CursorColor, ImageFormat, InputAction,
    MouseButton, OperationMode, PointI32, VirtualCursor, WindowId,
};
use crunch_mouse_linux::{
    LinuxBackend, MouseRuntime, OverlayHost, RuntimeConfig, VirtualDisplayConfig,
    VirtualDisplayKind, X11OverlayManager,
};
use crunch_mouse_runtime::CaptureOptions;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

#[test]
fn headless_without_display_degrades_safely_without_panicking() {
    let backend = LinuxBackend::with_display(None);
    let runtime = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            mode: OperationMode::StrictIsolated,
            enable_overlay: true,
            enable_hotkey: false,
            enable_human_monitor: true,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );

    let caps = runtime.platform_capabilities();
    assert_eq!(caps.platform_name, "linux");
    assert!(caps.supports_native_strict_isolated);
    assert!(caps.supports_virtual_display_isolation);
    assert!(!caps.supports_overlay);
    assert!(!caps.supports_human_monitor);

    assert!(runtime.list_windows(false).is_empty());

    let shot = runtime
        .screenshot(
            "headless-agent",
            None,
            None,
            CaptureTarget::Desktop,
            CaptureOptions::default(),
        )
        .expect("headless capture returns structured Unavailable status without panicking");
    assert!(
        matches!(shot.status, CaptureStatus::Unavailable { .. }),
        "expected CaptureStatus::Unavailable without DISPLAY, got: {:?}",
        shot.status
    );

    let dummy_wid = WindowId::from_native(0x1234, 99999, 1);
    assert!(matches!(
        runtime.resolve_window(dummy_wid),
        Err(CoreError::WindowNotFound { .. })
    ));
}

#[test]
fn xvfb_isolated_virtual_display_window_capture_overlay_and_xtest_e2e() {
    let has_xvfb = Command::new("Xvfb")
        .arg("-help")
        .output()
        .is_ok();
    if !has_xvfb {
        eprintln!("skipping live Xvfb E2E test: Xvfb binary not installed in PATH");
        return;
    }

    let backend = LinuxBackend::with_display(None);
    let session = backend
        .start_virtual_display(VirtualDisplayConfig {
            kind: VirtualDisplayKind::Xvfb,
            width: 640,
            height: 480,
            depth: 24,
            display_num: None,
            title: None,
        })
        .expect("start isolated Xvfb virtual display");
    let display_name = session.display_name().to_string();
    assert!(backend.is_active_display_isolated());

    // Create a real X11 test window inside the isolated Xvfb display.
    let (test_conn, screen_num) =
        RustConnection::connect(Some(display_name.as_str())).expect("connect to Xvfb");
    let root = test_conn.setup().roots[screen_num].root;
    let test_win = test_conn.generate_id().expect("generate window id");
    let aux = CreateWindowAux::new()
        .background_pixel(0x0022_88CC)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::POINTER_MOTION,
        );
    test_conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            test_win,
            root,
            40,
            50,
            320,
            240,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )
        .expect("create X11 window");

    // Set WM_NAME, _NET_WM_NAME, _NET_WM_PID, and WM_CLASS.
    let net_wm_name = test_conn
        .intern_atom(false, b"_NET_WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let utf8_string = test_conn
        .intern_atom(false, b"UTF8_STRING")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let net_wm_pid = test_conn
        .intern_atom(false, b"_NET_WM_PID")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let title = b"crunch-mouse Xvfb E2E Target";
    test_conn
        .change_property(
            PropMode::REPLACE,
            test_win,
            net_wm_name,
            utf8_string,
            8,
            title.len() as u32,
            title,
        )
        .unwrap();
    let pid_bytes = std::process::id().to_ne_bytes();
    test_conn
        .change_property(
            PropMode::REPLACE,
            test_win,
            net_wm_pid,
            AtomEnum::CARDINAL,
            32,
            1,
            &pid_bytes,
        )
        .unwrap();
    let wm_class = b"crunch-test\0CrunchTestApp\0";
    test_conn
        .change_property(
            PropMode::REPLACE,
            test_win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            8,
            wm_class.len() as u32,
            wm_class,
        )
        .unwrap();
    test_conn.map_window(test_win).unwrap();
    test_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(80));

    let runtime = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            mode: OperationMode::StrictIsolated,
            enable_overlay: false,
            enable_hotkey: false,
            enable_human_monitor: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );

    // 1. Enumerate windows & verify x11: canonical ID + /proc/<pid>/stat reuse guard.
    let windows = runtime.list_windows(false);
    let found = windows
        .iter()
        .find(|w| w.native_id() == u64::from(test_win))
        .expect("Xvfb test window must appear in list_windows");
    assert_eq!(found.title, "crunch-mouse Xvfb E2E Target");
    assert_eq!(found.pid, std::process::id());
    assert!(found.process_start_time_100ns > 0);
    assert!(found.canonical_id.starts_with("x11:"));
    assert!(found.available_backends.contains(&BackendKind::VirtualDisplayInput));

    let parsed_wid: WindowId = found.canonical_id.parse().expect("parse x11: canonical_id");
    assert_eq!(parsed_wid, found.window_id);

    let forged = WindowId::from_native(
        found.native_id(),
        found.pid,
        found.process_start_time_100ns + 1,
    );
    assert!(matches!(
        runtime.resolve_window(forged),
        Err(CoreError::WindowNotFound { .. })
    ));

    // 2. Assign window & capture PNG + VLM JPEG with grid overlay.
    let (cursor, _) = runtime
        .assign_window("linux-ai", parsed_wid, Some("xvfb-e2e".into()), None, None, None, true)
        .expect("assign_window on Xvfb target");

    let png_shot = runtime
        .screenshot(
            "linux-ai",
            Some(&cursor.cursor_id),
            Some(parsed_wid),
            CaptureTarget::Window,
            CaptureOptions {
                grid: true,
                grid_step: 100,
                ..Default::default()
            },
        )
        .expect("screenshot PNG on Xvfb");
    assert!(matches!(png_shot.status, CaptureStatus::Captured { .. }));
    assert!(png_shot.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let jpeg_shot = runtime
        .screenshot(
            "linux-ai",
            Some(&cursor.cursor_id),
            Some(parsed_wid),
            CaptureTarget::Window,
            CaptureOptions {
                format: ImageFormat::Jpeg,
                quality: 75,
                max_width: Some(160),
                ..Default::default()
            },
        )
        .expect("screenshot JPEG on Xvfb");
    assert!(matches!(jpeg_shot.status, CaptureStatus::Captured { .. }));
    assert_eq!(jpeg_shot.mime_type, "image/jpeg");
    assert!(jpeg_shot.png_bytes.len() > 64);

    // 3. Execute isolated XTest click & key press -> verify real X11 events arrive on test_win!
    let click_out = runtime
        .execute_action(
            "linux-ai",
            &cursor.cursor_id,
            parsed_wid,
            InputAction::Click {
                x: 80,
                y: 60,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .expect("isolated XTest click");
    assert_eq!(click_out.backend, BackendKind::VirtualDisplayInput);
    assert!(!click_out.side_effects.moved_physical_cursor);
    assert!(!click_out.side_effects.changed_foreground_window);

    let key_out = runtime
        .execute_action(
            "linux-ai",
            &cursor.cursor_id,
            parsed_wid,
            InputAction::PressKey {
                key: "a".into(),
                modifiers: vec![],
            },
            None,
            false,
        )
        .expect("isolated XTest key press");
    assert_eq!(key_out.backend, BackendKind::VirtualDisplayInput);

    let mut saw_button_press = false;
    let mut saw_key_press = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && (!saw_button_press || !saw_key_press) {
        while let Ok(Some(ev)) = test_conn.poll_for_event() {
            match ev {
                Event::ButtonPress(bp) if bp.event == test_win && bp.detail == 1 => {
                    saw_button_press = true;
                }
                Event::KeyPress(kp) if kp.event == test_win => {
                    saw_key_press = true;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_button_press, "isolated XTest click must deliver real X11 ButtonPress");
    assert!(saw_key_press, "isolated XTest press_key must deliver real X11 KeyPress");

    // 4. Verify XShape click-through overlay works cleanly on X11.
    let overlay = X11OverlayManager::start(display_name.clone()).expect("start X11OverlayManager");
    let mut cur = VirtualCursor::new("linux-ai", "ov-cur-1", CursorColor::for_index(0));
    cur.visible = true;
    cur.position = PointI32::new(100, 100);
    overlay.sync_cursors(vec![cur]);
    let ov_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ov_deadline && overlay.stats().frames_rendered == 0 {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(overlay.stats().frames_rendered >= 1);
    assert!(!overlay.overlay_window_ids().is_empty());
    drop(overlay);

    // 5. Clean up & drop isolated Xvfb session.
    runtime.unassign_window("linux-ai", parsed_wid).unwrap();
    drop(test_conn);
    drop(runtime);
    drop(session);
}
