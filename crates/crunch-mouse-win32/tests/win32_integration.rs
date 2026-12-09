use std::thread;
use std::time::Duration;

use crunch_mouse_core::{
    CaptureStatus, CaptureTarget, CoordinateSpace, CoreError, ElementAction, InputAction,
    MouseButton, OperationMode, PointF64, WindowId,
};
use crunch_mouse_win32::{
    get_foreground_hwnd, CaptureOptions, RuntimeConfig, TestOccluderWindow, TestWin32App,
    Win32Runtime,
};

#[test]
fn win32_background_input_uia_capture_and_non_interference() {
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: false,
        ..Default::default()
    });

    let app = TestWin32App::spawn("crunch-mouse Integration Target", 140, 140, 440, 360)
        .expect("spawn test app");
    let win = app.window_info().expect("window_info");
    let wid = win.window_id;

    // Verify HWND-reuse protection: mutated start time must fail to resolve.
    let forged = WindowId::new(wid.hwnd, wid.pid, wid.process_start_time_100ns + 1);
    assert!(matches!(
        runtime.resolve_window(forged),
        Err(CoreError::WindowNotFound { .. })
    ));

    // Create 4 concurrent virtual cursors (FR-002).
    let mut cursors = Vec::new();
    for i in 0..4 {
        let c = runtime
            .create_cursor(&format!("it-agent-{i}"), None, None, None)
            .unwrap();
        cursors.push(c.cursor_id);
    }

    // Unacquired window action must be denied.
    let unacq = runtime.execute_action(
        "it-agent-0",
        &cursors[0],
        wid,
        InputAction::Click {
            x: 100,
            y: 220,
            button: MouseButton::Left,
        },
        None,
        false,
    );
    assert!(matches!(unacq, Err(CoreError::WindowNotAcquired { .. })));

    // Acquire window.
    runtime
        .acquire_window("it-agent-0", wid, Some(&cursors[0]))
        .unwrap();

    // Background PostMessage operations must NEVER pull TestWin32App to foreground!
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::Click {
                x: 100,
                y: 220,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::Click {
                x: 110,
                y: 220,
                button: MouseButton::Right,
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::DoubleClick {
                x: 115,
                y: 220,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::Drag {
                from_x: 60,
                from_y: 220,
                to_x: 240,
                to_y: 250,
                button: MouseButton::Left,
                steps: 6,
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::Scroll {
                x: 120,
                y: 220,
                delta_x: 120,
                delta_y: -120,
            },
            None,
            false,
        )
        .unwrap();
    let sample_text = "ASCII + 日本語テスト!";
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::TypeText {
                text: sample_text.into(),
                sensitive: false,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(60));

    assert_ne!(
        get_foreground_hwnd(),
        app.hwnd(),
        "background PostMessage input must never steal foreground focus"
    );
    let snap = app.snapshot();
    assert!(snap.left_clicks >= 1, "expected left click");
    assert!(snap.right_clicks >= 1, "expected right click");
    assert!(snap.double_clicks >= 1, "expected double click");
    assert!(snap.drags >= 1, "expected drag");
    assert_eq!(snap.scroll_delta_y, -120);
    assert_eq!(snap.scroll_delta_x, 120);
    assert!(
        snap.edit_text.contains(sample_text),
        "expected edit text '{}' to contain '{}'",
        snap.edit_text,
        sample_text
    );

    // UI Automation tree + InvokePattern + TogglePattern without stealing focus.
    let tree = runtime
        .get_ui_tree("it-agent-0", Some(&cursors[0]), wid, 4, 100)
        .unwrap();
    assert!(tree.untrusted_external_data);
    assert!(tree.element_count >= 3);

    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::InvokeElement {
                element_id: "name:Invoke Target".into(),
                element_action: ElementAction::Invoke,
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "it-agent-0",
            &cursors[0],
            wid,
            InputAction::InvokeElement {
                element_id: "name:Check Target".into(),
                element_action: ElementAction::Toggle,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(50));
    let snap2 = app.snapshot();
    assert!(snap2.button_invokes >= 1, "UIA InvokePattern must fire button");
    assert!(snap2.check_toggles >= 1, "UIA TogglePattern must toggle checkbox");
    assert_ne!(
        get_foreground_hwnd(),
        app.hwnd(),
        "UIA patterns must not steal foreground focus"
    );

    // Capture normal, occluded, minimized, and stale-snapshot rejection.
    let cap = runtime
        .screenshot(
            "it-agent-0",
            Some(&cursors[0]),
            Some(wid),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .unwrap();
    assert!(matches!(cap.status, CaptureStatus::Captured { .. }));
    assert!(!cap.png_bytes.is_empty());
    let snap_id = cap.meta.unwrap().snapshot_id;

    let occluder = TestOccluderWindow::spawn(100, 100, 520, 440).unwrap();
    let cap_occ = runtime
        .screenshot(
            "it-agent-0",
            Some(&cursors[0]),
            Some(wid),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .unwrap();
    assert!(matches!(cap_occ.status, CaptureStatus::Captured { .. }));
    assert!(!cap_occ.png_bytes.is_empty());
    drop(occluder);

    app.minimize();
    let cap_min = runtime
        .screenshot(
            "it-agent-0",
            Some(&cursors[0]),
            Some(wid),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .unwrap();
    assert_eq!(cap_min.status, CaptureStatus::Minimized);
    app.restore_noactivate();

    // Move & resize -> old snapshot_id must be rejected as stale!
    app.move_and_resize(190, 170, 470, 390);
    let live = runtime.resolve_window(wid).unwrap();
    let stale = runtime.resolve_point(
        &live,
        PointF64::new(0.5, 0.5),
        CoordinateSpace::Normalized,
        Some(&snap_id),
    );
    assert!(matches!(stale, Err(CoreError::StaleSnapshot { .. })));

    // Emergency stop immediately blocks all operations.
    runtime.emergency_stop("integration test stop");
    let blocked = runtime.execute_action(
        "it-agent-0",
        &cursors[0],
        wid,
        InputAction::Move { x: 10, y: 10 },
        None,
        false,
    );
    assert!(matches!(blocked, Err(CoreError::EmergencyStopActive { .. })));
}
