use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crunch_mouse_core::{
    AgentPermissions, AllowedOp, BackendCapabilities, BackendKind, BackendSelector,
    CoordinateContext, CoordinateSpace, CoreError, CursorStatus, EngineState, ExecutionOutcome,
    InputAction, InputBackend, MouseButton, OperationMode, PointF64, RectI32, SideEffectReport,
    SizeU32, SnapshotMeta, SnapshotValidator, StaleSnapshotReason, VerificationStatus, WindowId,
    WindowInfo,
};

fn sample_window(hwnd: u64, pid: u32, start: u64, app: &str) -> WindowInfo {
    let wid = WindowId::new(hwnd, pid, start);
    WindowInfo {
        canonical_id: wid.canonical(),
        window_id: wid,
        hwnd,
        pid,
        process_start_time_100ns: start,
        app_name: app.to_string(),
        title: "Sample App".to_string(),
        class_name: "SampleClass".to_string(),
        window_rect: RectI32::new(100, 200, 900, 800),
        client_rect: RectI32::new(108, 231, 892, 792),
        dpi: 144, // 150% DPI
        visible: true,
        minimized: false,
        owner_agent: None,
        available_backends: vec![BackendKind::Win32Message, BackendKind::UiAutomation],
        is_elevated: Some(false),
    }
}

#[test]
fn window_id_canonical_roundtrip_and_hwnd_reuse_protection() {
    let id1 = WindowId::new(0x001a_2b3c, 4242, 133_700_000_000_000);
    let s = id1.canonical();
    assert_eq!(s, "win:1a2b3c:4242:133700000000000");
    let parsed: WindowId = s.parse().expect("valid window id");
    assert_eq!(parsed, id1);

    // Same HWND reused by another process (different start time) MUST NOT match.
    let id_reused = WindowId::new(0x001a_2b3c, 4242, 133_700_000_000_999);
    assert_ne!(id1, id_reused);
    assert!("invalid:123".parse::<WindowId>().is_err());
}

#[test]
fn coordinate_transforms_all_six_spaces_with_dpi_and_scaling() {
    // Monitor located at negative X (left secondary monitor in multi-monitor setup).
    let monitor_rect = RectI32::new(-1920, 0, 0, 1080);
    let window_rect = RectI32::new(-1800, 100, -1000, 700); // 800x600
    let client_rect = RectI32::new(-1792, 132, -1008, 692); // 784x560
    let capture_rect = client_rect;
    // Downscaled capture image (half size: 392x280).
    let image_size = SizeU32::new(392, 280);

    let ctx = CoordinateContext {
        window_rect,
        client_rect,
        monitor_rect,
        capture_rect,
        image_size,
        dpi: 144,
    };

    assert!((ctx.dpi_scale() - 1.5).abs() < 1e-6);
    assert!((ctx.logical_to_physical(100.0) - 150.0).abs() < 1e-6);
    assert!((ctx.physical_to_logical(150.0) - 100.0).abs() < 1e-6);

    // Center of capture image (196, 140) -> normalized (0.5, 0.5) -> client (392, 280)
    // -> window (400, 312) -> desktop (-1400, 412) -> monitor (520, 412).
    let cap_pt = PointF64::new(196.0, 140.0);
    let norm = ctx
        .transform(cap_pt, CoordinateSpace::CaptureImage, CoordinateSpace::Normalized)
        .unwrap();
    assert!((norm.x - 0.5).abs() < 1e-6 && (norm.y - 0.5).abs() < 1e-6);

    let client = ctx
        .transform(norm, CoordinateSpace::Normalized, CoordinateSpace::Client)
        .unwrap();
    assert!((client.x - 392.0).abs() < 1e-6 && (client.y - 280.0).abs() < 1e-6);

    let win = ctx
        .transform(client, CoordinateSpace::Client, CoordinateSpace::Window)
        .unwrap();
    assert!((win.x - 400.0).abs() < 1e-6 && (win.y - 312.0).abs() < 1e-6);

    let desk = ctx
        .transform(win, CoordinateSpace::Window, CoordinateSpace::DesktopAbsolute)
        .unwrap();
    assert!((desk.x - (-1400.0)).abs() < 1e-6 && (desk.y - 412.0).abs() < 1e-6);

    let mon = ctx
        .transform(desk, CoordinateSpace::DesktopAbsolute, CoordinateSpace::Monitor)
        .unwrap();
    assert!((mon.x - 520.0).abs() < 1e-6 && (mon.y - 412.0).abs() < 1e-6);

    // Roundtrip back to CaptureImage.
    let roundtrip = ctx
        .transform(mon, CoordinateSpace::Monitor, CoordinateSpace::CaptureImage)
        .unwrap();
    assert!((roundtrip.x - 196.0).abs() < 1e-6 && (roundtrip.y - 140.0).abs() < 1e-6);

    // Normalized out-of-range rejected.
    assert!(ctx
        .transform(
            PointF64::new(1.2, 0.5),
            CoordinateSpace::Normalized,
            CoordinateSpace::Client
        )
        .is_err());
}

#[test]
fn snapshot_validator_rejects_moved_resized_minimized_dpi_and_reused_hwnd() {
    let win = sample_window(0x100, 10, 500, "test.exe");
    let snap = SnapshotMeta {
        snapshot_id: "snap-1".into(),
        window_id: win.window_id,
        window_rect: win.window_rect,
        client_rect: win.client_rect,
        capture_rect: win.window_rect,
        image_size: SizeU32::new(800, 600),
        dpi: win.dpi,
        generation: 1,
        captured_at_ms: 1000,
    };

    assert!(SnapshotValidator::validate(&snap, &win, Some(1500), Some(5000)).is_ok());

    // Moved window
    let mut moved = win.clone();
    moved.window_rect = RectI32::new(120, 200, 920, 800);
    assert!(matches!(
        SnapshotValidator::validate(&snap, &moved, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowMoved { .. },
            ..
        })
    ));

    // Resized window
    let mut resized = win.clone();
    resized.window_rect = RectI32::new(100, 200, 950, 800);
    assert!(matches!(
        SnapshotValidator::validate(&snap, &resized, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowResized { .. },
            ..
        })
    ));

    // DPI changed
    let mut dpi_changed = win.clone();
    dpi_changed.dpi = 96;
    assert!(matches!(
        SnapshotValidator::validate(&snap, &dpi_changed, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::DpiChanged { .. },
            ..
        })
    ));

    // Minimized
    let mut minimized = win.clone();
    minimized.minimized = true;
    assert!(matches!(
        SnapshotValidator::validate(&snap, &minimized, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowMinimized,
            ..
        })
    ));

    // Reused HWND (different start time)
    let reused = sample_window(0x100, 10, 999, "other.exe");
    assert!(matches!(
        SnapshotValidator::validate(&snap, &reused, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowClosedOrReused,
            ..
        })
    ));
}

struct MockBackend {
    kind: BackendKind,
    non_interfering: bool,
    succeeds: bool,
    may_have_executed: bool,
    calls: Arc<AtomicUsize>,
}

impl InputBackend for MockBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        BackendCapabilities {
            kind: self.kind,
            supported_ops: vec![AllowedOp::Click],
            non_interfering: self.non_interfering,
            supports_unicode_text: true,
            supports_background_window: self.non_interfering,
            notes: vec![],
        }
    }

    fn execute(
        &self,
        _window: &WindowInfo,
        _action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ExecutionOutcome {
            backend: self.kind,
            dispatched: self.succeeds,
            verification: if self.succeeds {
                VerificationStatus::Verified {
                    evidence: "mock".into(),
                }
            } else {
                VerificationStatus::Failed {
                    error: "mock_fail".into(),
                }
            },
            side_effects: SideEffectReport {
                moved_physical_cursor: !self.non_interfering,
                changed_foreground_window: !self.non_interfering,
                modified_clipboard: false,
                dispatched_to_target: self.succeeds,
                may_have_executed: self.may_have_executed,
            },
            latency_ms: 0.5,
        })
    }
}

#[test]
fn backend_selector_forbids_sendinput_in_strict_isolated_and_prevents_double_exec() {
    let win = sample_window(1, 2, 3, "app.exe");
    let click = InputAction::Click {
        x: 10,
        y: 10,
        button: MouseButton::Left,
    };

    // 1. Only SendInput available -> MUST be rejected in StrictIsolated!
    let send_calls = Arc::new(AtomicUsize::new(0));
    let only_send: Vec<Box<dyn InputBackend>> = vec![Box::new(MockBackend {
        kind: BackendKind::SendInput,
        non_interfering: false,
        succeeds: true,
        may_have_executed: true,
        calls: Arc::clone(&send_calls),
    })];
    let res = BackendSelector::execute_with_fallback(
        &only_send,
        OperationMode::StrictIsolated,
        &win,
        &click,
    );
    assert!(matches!(res, Err(CoreError::NoCompatibleBackend { .. })));
    assert_eq!(send_calls.load(Ordering::SeqCst), 0);

    // 2. Primary fails with may_have_executed=true -> MUST NOT retry on secondary (FR-006).
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let secondary_calls = Arc::new(AtomicUsize::new(0));
    let pair: Vec<Box<dyn InputBackend>> = vec![
        Box::new(MockBackend {
            kind: BackendKind::Win32Message,
            non_interfering: true,
            succeeds: false,
            may_have_executed: true,
            calls: Arc::clone(&primary_calls),
        }),
        Box::new(MockBackend {
            kind: BackendKind::UiAutomation,
            non_interfering: true,
            succeeds: true,
            may_have_executed: true,
            calls: Arc::clone(&secondary_calls),
        }),
    ];
    let out = BackendSelector::execute_with_fallback(
        &pair,
        OperationMode::StrictIsolated,
        &win,
        &click,
    )
    .unwrap();
    assert_eq!(out.backend, BackendKind::Win32Message);
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(secondary_calls.load(Ordering::SeqCst), 0);

    // 3. Primary fails with may_have_executed=false -> safely falls back to non-interfering secondary.
    let p2 = Arc::new(AtomicUsize::new(0));
    let s2 = Arc::new(AtomicUsize::new(0));
    let safe_pair: Vec<Box<dyn InputBackend>> = vec![
        Box::new(MockBackend {
            kind: BackendKind::Win32Message,
            non_interfering: true,
            succeeds: false,
            may_have_executed: false,
            calls: Arc::clone(&p2),
        }),
        Box::new(MockBackend {
            kind: BackendKind::UiAutomation,
            non_interfering: true,
            succeeds: true,
            may_have_executed: true,
            calls: Arc::clone(&s2),
        }),
    ];
    let out2 = BackendSelector::execute_with_fallback(
        &safe_pair,
        OperationMode::StrictIsolated,
        &win,
        &click,
    )
    .unwrap();
    assert_eq!(out2.backend, BackendKind::UiAutomation);
    assert_eq!(p2.load(Ordering::SeqCst), 1);
    assert_eq!(s2.load(Ordering::SeqCst), 1);
}

#[test]
fn engine_state_enforces_ownership_permissions_pause_emergency_stop_and_redaction() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let win = sample_window(0x200, 42, 777, "notepad.exe");
    let denied_win = sample_window(0x300, 43, 888, "consent.exe");

    let c1 = engine
        .create_cursor("agent-a", None, Some(AgentPermissions::default()), None)
        .unwrap();
    let c2 = engine
        .create_cursor("agent-b", None, Some(AgentPermissions::default()), None)
        .unwrap();

    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };

    // Unacquired window denied (FR-014).
    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::WindowNotAcquired { .. })
    ));

    // Sensitive denied app rejected at acquire_window (FR-024).
    assert!(matches!(
        engine.acquire_window("agent-a", &denied_win, Some(&c1.cursor_id)),
        Err(CoreError::PermissionDenied { .. })
    ));

    // Exclusive acquisition: agent-a acquires, agent-b is rejected.
    engine
        .acquire_window("agent-a", &win, Some(&c1.cursor_id))
        .unwrap();
    assert!(matches!(
        engine.acquire_window("agent-b", &win, Some(&c2.cursor_id)),
        Err(CoreError::WindowAlreadyOwned { .. })
    ));

    // Authorized action succeeds for owner.
    assert!(engine
        .authorize_action("agent-a", &c1.cursor_id, &win, &click, None)
        .is_ok());

    // Pause blocks operations until resumed.
    engine.pause_agent("agent-a");
    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::AgentNotActive { .. })
    ));
    engine.resume_agent("agent-a").unwrap();
    assert!(engine
        .authorize_action("agent-a", &c1.cursor_id, &win, &click, None)
        .is_ok());

    // Hold a mouse button and key, then trigger emergency stop (FR-027).
    engine.apply_cursor_update(
        &c1.cursor_id,
        None,
        &InputAction::MouseDown {
            x: 10,
            y: 10,
            button: MouseButton::Left,
        },
        "hold",
    );
    engine.apply_cursor_update(
        &c1.cursor_id,
        None,
        &InputAction::KeyDown {
            key: "Shift".into(),
        },
        "hold_key",
    );

    let releases = engine.trigger_emergency_stop("test stop");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].pressed_buttons, vec![MouseButton::Left]);
    assert_eq!(releases[0].held_keys, vec!["Shift".to_string()]);
    assert_eq!(
        engine.get_cursor(&c1.cursor_id).unwrap().status,
        CursorStatus::Stopped
    );

    // All new ops & cursor creation immediately rejected while stopped.
    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::EmergencyStopActive { .. })
    ));
    assert!(matches!(
        engine.create_cursor("agent-c", None, None, None),
        Err(CoreError::EmergencyStopActive { .. })
    ));

    // Sensitive text is never logged in plaintext (FR-030).
    let secret = "SuperSecretPassword123!";
    engine.record_audit(
        "agent-a",
        None,
        Some(win.window_id),
        &InputAction::TypeText {
            text: secret.into(),
            sensitive: true,
        },
        Some(BackendKind::Win32Message),
        VerificationStatus::Unverified {
            reason: "test".into(),
        },
        None,
    );
    let last = engine.audit_log().last().unwrap();
    assert!(!last.detail.contains(secret));
    assert!(last.detail.contains("redacted"));
}
