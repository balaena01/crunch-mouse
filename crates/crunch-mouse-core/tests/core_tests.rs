use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crunch_mouse_core::{
    AcquiredWindowTarget, AgentPermissions, AllowedOp, BackendCapabilities, BackendKind,
    BackendSelector, CoordinateContext, CoordinateSpace, CoreError, CursorStatus, DialogInfo,
    DialogInheritancePolicy, DialogKind, EngineEvent, EngineState, ExecutionOutcome,
    HumanActivitySample, InputAction, InputBackend, LockMode, MouseButton, OperationMode,
    PointF64, PointI32, PreemptionTransition, RectI32, ResourceKind, ResourceManager,
    ResumePolicy, SideEffectReport, SizeU32, SnapshotMeta, SnapshotValidator, StaleSnapshotReason,
    VerificationStatus, WindowId, WindowInfo,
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

    let id_reused = WindowId::new(0x001a_2b3c, 4242, 133_700_000_000_999);
    assert_ne!(id1, id_reused);
    assert!("invalid:123".parse::<WindowId>().is_err());
}

#[test]
fn coordinate_transforms_all_six_spaces_with_dpi_and_scaling() {
    let monitor_rect = RectI32::new(-1920, 0, 0, 1080);
    let window_rect = RectI32::new(-1800, 100, -1000, 700);
    let client_rect = RectI32::new(-1792, 132, -1008, 692);
    let capture_rect = client_rect;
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

    let cap_pt = PointF64::new(196.0, 140.0);
    let norm = ctx
        .transform(
            cap_pt,
            CoordinateSpace::CaptureImage,
            CoordinateSpace::Normalized,
        )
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
        .transform(
            win,
            CoordinateSpace::Window,
            CoordinateSpace::DesktopAbsolute,
        )
        .unwrap();
    assert!((desk.x - (-1400.0)).abs() < 1e-6 && (desk.y - 412.0).abs() < 1e-6);

    let mon = ctx
        .transform(
            desk,
            CoordinateSpace::DesktopAbsolute,
            CoordinateSpace::Monitor,
        )
        .unwrap();
    assert!((mon.x - 520.0).abs() < 1e-6 && (mon.y - 412.0).abs() < 1e-6);

    let roundtrip = ctx
        .transform(mon, CoordinateSpace::Monitor, CoordinateSpace::CaptureImage)
        .unwrap();
    assert!((roundtrip.x - 196.0).abs() < 1e-6 && (roundtrip.y - 140.0).abs() < 1e-6);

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

    let mut moved = win.clone();
    moved.window_rect = RectI32::new(120, 200, 920, 800);
    assert!(matches!(
        SnapshotValidator::validate(&snap, &moved, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowMoved { .. },
            ..
        })
    ));

    let mut resized = win.clone();
    resized.window_rect = RectI32::new(100, 200, 950, 800);
    assert!(matches!(
        SnapshotValidator::validate(&snap, &resized, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowResized { .. },
            ..
        })
    ));

    let mut dpi_changed = win.clone();
    dpi_changed.dpi = 96;
    assert!(matches!(
        SnapshotValidator::validate(&snap, &dpi_changed, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::DpiChanged { .. },
            ..
        })
    ));

    let mut minimized = win.clone();
    minimized.minimized = true;
    assert!(matches!(
        SnapshotValidator::validate(&snap, &minimized, None, None),
        Err(CoreError::StaleSnapshot {
            reason: StaleSnapshotReason::WindowMinimized,
            ..
        })
    ));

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
                focus_warning: None,
            },
            latency_ms: 0.5,
            diff: None,
        })
    }
}

#[test]
fn chrome_strict_isolated_allows_win32_message_and_uia_without_sendinput() {
    struct OpBackend {
        kind: BackendKind,
        ops: Vec<AllowedOp>,
        non_interfering: bool,
        calls: Arc<AtomicUsize>,
    }

    impl InputBackend for OpBackend {
        fn kind(&self) -> BackendKind {
            self.kind
        }

        fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
            BackendCapabilities {
                kind: self.kind,
                supported_ops: self.ops.clone(),
                non_interfering: self.non_interfering,
                supports_unicode_text: self.kind == BackendKind::Win32Message,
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
                dispatched: true,
                verification: VerificationStatus::Verified {
                    evidence: "mock".into(),
                },
                side_effects: SideEffectReport {
                    moved_physical_cursor: !self.non_interfering,
                    changed_foreground_window: !self.non_interfering,
                    modified_clipboard: false,
                    dispatched_to_target: true,
                    may_have_executed: true,
                    focus_warning: None,
                },
                latency_ms: 0.5,
                diff: None,
            })
        }
    }

    let mut win = sample_window(1, 2, 3, "CHROME.EXE");
    win.class_name = "Chrome_WidgetWin_1".into();
    let strict = OperationMode::StrictIsolated;
    let win32_calls = Arc::new(AtomicUsize::new(0));
    let uia_calls = Arc::new(AtomicUsize::new(0));
    let send_calls = Arc::new(AtomicUsize::new(0));
    let routes: Vec<Box<dyn InputBackend>> = vec![
        Box::new(OpBackend {
            kind: BackendKind::SendInput,
            ops: vec![AllowedOp::Click],
            non_interfering: false,
            calls: send_calls.clone(),
        }),
        Box::new(OpBackend {
            kind: BackendKind::Win32Message,
            ops: vec![
                AllowedOp::Move,
                AllowedOp::Click,
                AllowedOp::DoubleClick,
                AllowedOp::MouseDownUp,
                AllowedOp::Drag,
                AllowedOp::Scroll,
                AllowedOp::TypeText,
                AllowedOp::PressKey,
                AllowedOp::KeyCombo,
            ],
            non_interfering: true,
            calls: win32_calls.clone(),
        }),
        Box::new(OpBackend {
            kind: BackendKind::UiAutomation,
            ops: vec![AllowedOp::ReadUiTree, AllowedOp::InvokeElement],
            non_interfering: true,
            calls: uia_calls.clone(),
        }),
    ];

    let win32_actions = [
        InputAction::Move { x: 5, y: 6 },
        InputAction::Click {
            x: 10,
            y: 10,
            button: MouseButton::Left,
        },
        InputAction::DoubleClick {
            x: 10,
            y: 10,
            button: MouseButton::Left,
        },
        InputAction::Drag {
            from_x: 1,
            from_y: 2,
            to_x: 20,
            to_y: 25,
            button: MouseButton::Left,
            steps: 2,
        },
        InputAction::Scroll {
            x: 10,
            y: 10,
            delta_x: 0,
            delta_y: -120,
        },
        InputAction::TypeText {
            text: "hello".into(),
            sensitive: false,
        },
        InputAction::PressKey {
            key: "Enter".into(),
            modifiers: vec![],
        },
    ];
    for action in &win32_actions {
        let out = BackendSelector::execute_with_fallback(&routes, strict, &win, action).unwrap();
        assert_eq!(out.backend, BackendKind::Win32Message);
        assert!(out.dispatched);
    }
    assert_eq!(win32_calls.load(Ordering::SeqCst), win32_actions.len());

    let invoke = InputAction::InvokeElement {
        element_id: "uia:submit".into(),
        element_action: crunch_mouse_core::ElementAction::Invoke,
    };
    let out = BackendSelector::execute_with_fallback(&routes, strict, &win, &invoke).unwrap();
    assert_eq!(out.backend, BackendKind::UiAutomation);
    assert!(out.dispatched);
    assert_eq!(uia_calls.load(Ordering::SeqCst), 1);

    // SendInput must remain strictly forbidden in StrictIsolated even for Chrome.
    assert_eq!(send_calls.load(Ordering::SeqCst), 0);
    let only_send: Vec<Box<dyn InputBackend>> = vec![Box::new(MockBackend {
        kind: BackendKind::SendInput,
        non_interfering: false,
        succeeds: true,
        may_have_executed: true,
        calls: send_calls.clone(),
    })];
    assert!(matches!(
        BackendSelector::execute_with_fallback(&only_send, strict, &win, &win32_actions[1]),
        Err(CoreError::NoCompatibleBackend { .. })
    ));

    // Unknown app name with Chrome_WidgetWin class is also allowed on Win32Message.
    win.app_name = "pid-2".into();
    let out =
        BackendSelector::execute_with_fallback(&routes, strict, &win, &win32_actions[1]).unwrap();
    assert_eq!(out.backend, BackendKind::Win32Message);
}

#[test]
fn backend_selector_forbids_sendinput_in_strict_isolated_and_prevents_double_exec() {
    let win = sample_window(1, 2, 3, "app.exe");
    let click = InputAction::Click {
        x: 10,
        y: 10,
        button: MouseButton::Left,
    };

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
fn interrupted_chord_unwinds_pressed_modifiers_only() {
    let remaining = std::cell::Cell::new(2);
    let mut events = Vec::new();
    let result = crunch_mouse_core::backend::dispatch_chord(
        &[1, 2],
        3,
        &|| {
            let n = remaining.get();
            remaining.set(n - 1);
            if n == 0 {
                Err(CoreError::TargetMismatch)
            } else {
                Ok(())
            }
        },
        |down, key| {
            events.push((down, key));
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(events, [(true, 1), (true, 2), (false, 2), (false, 1)]);
}

#[test]
fn dispatch_fallback_only_after_confirmed_non_delivery() {
    struct Failing(CoreError);
    impl InputBackend for Failing {
        fn kind(&self) -> BackendKind {
            BackendKind::Cdp
        }
        fn capabilities(&self, _: &WindowInfo) -> BackendCapabilities {
            BackendCapabilities {
                kind: self.kind(),
                supported_ops: vec![AllowedOp::Click],
                non_interfering: true,
                supports_unicode_text: false,
                supports_background_window: true,
                notes: vec![],
            }
        }
        fn execute(&self, _: &WindowInfo, _: &InputAction) -> Result<ExecutionOutcome, CoreError> {
            Err(self.0.clone())
        }
    }
    let win = sample_window(1, 2, 3, "app.exe");
    let click = InputAction::Click {
        x: 10,
        y: 10,
        button: MouseButton::Left,
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let attempt = |error| {
        let pair: Vec<Box<dyn InputBackend>> = vec![
            Box::new(Failing(error)),
            Box::new(MockBackend {
                kind: BackendKind::Win32Message,
                non_interfering: true,
                succeeds: true,
                may_have_executed: true,
                calls: Arc::clone(&calls),
            }),
        ];
        BackendSelector::execute_with_fallback(&pair, OperationMode::StrictIsolated, &win, &click)
    };
    for err in [
        CoreError::IoError {
            reason: "partial write".into(),
        },
        CoreError::BackendExecutionFailed {
            backend: "mock".into(),
            message: "lost reply".into(),
        },
    ] {
        assert!(matches!(
            attempt(err),
            Err(CoreError::DeliveryUncertain { .. })
        ));
    }
    for err in [
        CoreError::PermissionDenied {
            agent_id: "a".into(),
            operation: "click".into(),
            reason: "denied".into(),
        },
        CoreError::TargetMismatch,
        CoreError::EmergencyStopActive {
            reason: "test".into(),
        },
    ] {
        assert_eq!(attempt(err.clone()), Err(err));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(attempt(CoreError::NoCompatibleBackend {
        reason: "unsupported".into()
    })
    .is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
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

    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::WindowNotAcquired { .. })
    ));

    assert!(matches!(
        engine.acquire_window("agent-a", &denied_win, Some(&c1.cursor_id)),
        Err(CoreError::PermissionDenied { .. })
    ));

    engine
        .acquire_window("agent-a", &win, Some(&c1.cursor_id))
        .unwrap();
    assert!(matches!(
        engine.acquire_window("agent-b", &win, Some(&c2.cursor_id)),
        Err(CoreError::WindowAlreadyOwned { .. })
    ));

    assert!(engine
        .authorize_action("agent-a", &c1.cursor_id, &win, &click, None)
        .is_ok());

    engine.pause_agent("agent-a");
    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::AgentNotActive { .. })
    ));
    engine.resume_agent("agent-a").unwrap();
    assert!(engine
        .authorize_action("agent-a", &c1.cursor_id, &win, &click, None)
        .is_ok());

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

    assert!(matches!(
        engine.authorize_action("agent-a", &c1.cursor_id, &win, &click, None),
        Err(CoreError::EmergencyStopActive { .. })
    ));
    assert!(matches!(
        engine.create_cursor("agent-c", None, None, None),
        Err(CoreError::EmergencyStopActive { .. })
    ));

    // Sensitive text AND UIA password field are strictly [REDACTED] (FR-029 / FR-030).
    let secret = "SuperSecretPassword123!";
    let e1 = engine.record_audit(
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
        1.2,
        false,
        None,
    );
    assert_eq!(e1.detail, "[REDACTED]");
    assert!(!e1.detail.contains(secret));

    let e2 = engine.record_audit(
        "agent-a",
        None,
        Some(win.window_id),
        &InputAction::TypeText {
            text: secret.into(),
            sensitive: false,
        },
        Some(BackendKind::Win32Message),
        VerificationStatus::Unverified {
            reason: "test".into(),
        },
        1.0,
        true, // UIA IsPassword detected!
        None,
    );
    assert_eq!(e2.detail, "[REDACTED]");
}

#[test]
fn resource_manager_shared_read_exclusive_conflict_cycles_and_strict_isolated() {
    let mut mgr = ResourceManager::new();
    let r1 = ResourceKind::Window {
        window_id: WindowId::new(1, 100, 1000),
    };
    let r2 = ResourceKind::Window {
        window_id: WindowId::new(2, 100, 1000),
    };

    // STRICT_ISOLATED forbids PhysicalInput, ForegroundFocus, Clipboard (FR-016/020).
    for forbidden in [
        ResourceKind::PhysicalInput,
        ResourceKind::ForegroundFocus,
        ResourceKind::Clipboard,
    ] {
        assert!(matches!(
            mgr.acquire(
                "agent-a",
                forbidden,
                LockMode::ExclusiveWrite,
                OperationMode::StrictIsolated,
                100
            ),
            Err(CoreError::ModeViolation { .. })
        ));
    }

    // Concurrent SharedRead locks are allowed for multiple agents (FR-017).
    mgr.acquire(
        "agent-a",
        r1.clone(),
        LockMode::SharedRead,
        OperationMode::StrictIsolated,
        100,
    )
    .unwrap();
    mgr.acquire(
        "agent-b",
        r1.clone(),
        LockMode::SharedRead,
        OperationMode::StrictIsolated,
        101,
    )
    .unwrap();

    // ExclusiveWrite denied while another agent holds SharedRead.
    assert!(matches!(
        mgr.acquire(
            "agent-a",
            r1.clone(),
            LockMode::ExclusiveWrite,
            OperationMode::StrictIsolated,
            102
        ),
        Err(CoreError::ResourceLocked { .. })
    ));

    // After agent-b releases SharedRead, agent-a can upgrade to ExclusiveWrite.
    assert!(mgr.release("agent-b", &r1));
    mgr.acquire(
        "agent-a",
        r1.clone(),
        LockMode::ExclusiveWrite,
        OperationMode::StrictIsolated,
        103,
    )
    .unwrap();

    // Agent-b acquires r2 exclusively, then waits for r1 -> valid wait edge.
    mgr.acquire(
        "agent-b",
        r2.clone(),
        LockMode::ExclusiveWrite,
        OperationMode::StrictIsolated,
        104,
    )
    .unwrap();
    mgr.register_wait("agent-b", &r1).unwrap();

    // Now agent-a requests r2 -> wait-for graph cycle (agent-a -> agent-b -> agent-a) MUST be rejected!
    assert!(matches!(
        mgr.acquire(
            "agent-a",
            r2.clone(),
            LockMode::ExclusiveWrite,
            OperationMode::StrictIsolated,
            105
        ),
        Err(CoreError::CircularResourceDependency { .. })
    ));

    // Process-level conflict across sibling windows of the same PID (FR-016).
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let w_a = sample_window(0x10, 555, 9000, "multiwin.exe");
    let w_b = sample_window(0x20, 555, 9000, "multiwin.exe");
    engine
        .acquire_window_opts("agent-a", &w_a, None, true)
        .unwrap();
    assert!(matches!(
        engine.acquire_window("agent-b", &w_b, None),
        Err(CoreError::ResourceLocked { .. })
    ));
}

#[test]
fn human_preemption_auto_pause_idle_resume_explicit_and_abort() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    engine.set_default_resume_policy(ResumePolicy::AutoAfterIdleMs { idle_ms: 500 });
    let win = sample_window(0x500, 77, 1234, "editor.exe");
    let c = engine.create_cursor("agent-h", None, None, None).unwrap();
    engine
        .acquire_window("agent-h", &win, Some(&c.cursor_id))
        .unwrap();

    let target = vec![(
        "agent-h".to_string(),
        AcquiredWindowTarget {
            window_id: win.window_id,
            window_rect: win.window_rect,
            visible: true,
            minimized: false,
        },
    )];

    // Baseline sample (outside target window).
    let t0 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 1000,
            foreground_hwnd: 0x9999,
            cursor_pos: PointI32::new(10, 10),
            cursor_root_hwnd: 0x9999,
            sampled_at_ms: 10_000,
            ..Default::default()
        },
        &target,
    );
    assert!(t0.is_empty());

    // Human clicks/focuses the AI-acquired window -> immediately PausedByHuman!
    let t1 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 1200,
            foreground_hwnd: win.hwnd,
            cursor_pos: PointI32::new(300, 300),
            cursor_root_hwnd: win.hwnd,
            mouse_button_active: Some(true),
            sampled_at_ms: 10_200,
            ..Default::default()
        },
        &target,
    );
    assert!(matches!(
        t1.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));
    assert_eq!(
        engine.get_cursor(&c.cursor_id).unwrap().status,
        CursorStatus::PausedByHuman
    );

    // Actions are rejected while paused by human.
    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };
    assert!(matches!(
        engine.authorize_action("agent-h", &c.cursor_id, &win, &click, None),
        Err(CoreError::PausedByHuman { .. })
    ));

    // Human switches focus away and stays idle for >= 500ms -> AutoResumed!
    let t2 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 1200,
            foreground_hwnd: 0x9999,
            cursor_pos: PointI32::new(300, 300),
            cursor_root_hwnd: 0x9999,
            sampled_at_ms: 10_800,
            ..Default::default()
        },
        &target,
    );
    assert!(matches!(
        t2.as_slice(),
        [PreemptionTransition::AutoResumed { .. }]
    ));
    assert!(engine
        .authorize_action("agent-h", &c.cursor_id, &win, &click, None)
        .is_ok());

    // Switch to ExplicitResume -> does NOT auto-resume after idle; requires resume_agent.
    engine.set_agent_resume_policy("agent-h", ResumePolicy::ExplicitResume);
    let _ = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 2000,
            foreground_hwnd: win.hwnd,
            cursor_pos: PointI32::new(320, 320),
            cursor_root_hwnd: win.hwnd,
            mouse_button_active: Some(true),
            sampled_at_ms: 12_000,
            ..Default::default()
        },
        &target,
    );
    let still_paused = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 2000,
            foreground_hwnd: 0x9999,
            cursor_pos: PointI32::new(320, 320),
            cursor_root_hwnd: 0x9999,
            sampled_at_ms: 20_000,
            ..Default::default()
        },
        &target,
    );
    assert!(still_paused.is_empty());
    assert!(matches!(
        engine.authorize_action("agent-h", &c.cursor_id, &win, &click, None),
        Err(CoreError::PausedByHuman { .. })
    ));
    engine.resume_agent("agent-h").unwrap();
    assert!(engine
        .authorize_action("agent-h", &c.cursor_id, &win, &click, None)
        .is_ok());

    // Abort policy transitions cursor to Stopped immediately.
    engine.set_agent_resume_policy("agent-h", ResumePolicy::Abort);
    let t_abort = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 3000,
            foreground_hwnd: win.hwnd,
            cursor_pos: PointI32::new(340, 340),
            cursor_root_hwnd: win.hwnd,
            mouse_button_active: Some(true),
            sampled_at_ms: 21_000,
            ..Default::default()
        },
        &target,
    );
    assert!(matches!(
        t_abort.as_slice(),
        [PreemptionTransition::AbortedByHuman { .. }]
    ));
    assert_eq!(
        engine.get_cursor(&c.cursor_id).unwrap().status,
        CursorStatus::Stopped
    );
}

#[test]
fn dialog_inheritance_opt_in_and_denies_elevated_and_system_dialogs() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let parent = sample_window(0x1000, 88, 5000, "myapp.exe");
    let child_win = sample_window(0x1001, 88, 5000, "myapp.exe");
    let elev_win = WindowInfo {
        is_elevated: Some(true),
        ..sample_window(0x1002, 88, 5000, "myapp.exe")
    };
    let uac_win = sample_window(0x1003, 99, 5001, "consent.exe");

    let c = engine.create_cursor("agent-d", None, None, None).unwrap();
    engine
        .acquire_window("agent-d", &parent, Some(&c.cursor_id))
        .unwrap();

    let owned_dialog = DialogInfo {
        window_id: child_win.window_id,
        canonical_id: child_win.canonical_id.clone(),
        owner_window_id: Some(parent.window_id),
        pid: parent.pid,
        app_name: "myapp.exe".into(),
        title: "Confirm Save".into(),
        class_name: child_win.class_name.clone(),
        kind: DialogKind::ConfirmDialog,
        is_elevated: Some(false),
        is_system_dialog: false,
        eligible_for_inheritance: true,
        denial_reason: None,
    };

    // Disabled by default -> denied.
    assert!(matches!(
        engine.inherit_dialog("agent-d", parent.window_id, &owned_dialog, &child_win, None),
        Err(CoreError::DialogInheritanceDenied { .. })
    ));

    // Opt-in enabled -> non-elevated owned dialog succeeds.
    engine.set_dialog_policy(DialogInheritancePolicy {
        enabled: true,
        allow_owned_dialogs: true,
        allow_popup_menus: true,
    });
    // Direct engine callers must not acquire a changed or unverified window.
    for is_elevated in [Some(true), None] {
        let live = WindowInfo {
            is_elevated,
            ..child_win.clone()
        };
        assert_eq!(
            engine.inherit_dialog("agent-d", parent.window_id, &owned_dialog, &live, None),
            Err(CoreError::TargetMismatch)
        );
        assert_eq!(engine.owner_of(live.window_id), None);
    }
    engine
        .inherit_dialog("agent-d", parent.window_id, &owned_dialog, &child_win, None)
        .unwrap();
    assert_eq!(engine.owner_of(child_win.window_id), Some("agent-d"));

    // Elevated dialog MUST NEVER auto-inherit even when policy is enabled (FR-015).
    let elevated_dialog = DialogInfo {
        window_id: elev_win.window_id,
        canonical_id: elev_win.canonical_id.clone(),
        owner_window_id: Some(parent.window_id),
        pid: parent.pid,
        app_name: "myapp.exe".into(),
        title: "Admin Settings".into(),
        class_name: elev_win.class_name.clone(),
        kind: DialogKind::ElevatedOrSystem,
        is_elevated: Some(true),
        is_system_dialog: true,
        eligible_for_inheritance: false,
        denial_reason: None,
    };
    assert!(matches!(
        engine.inherit_dialog("agent-d", parent.window_id, &elevated_dialog, &elev_win, None),
        Err(CoreError::DialogInheritanceDenied { .. })
    ));

    // UAC / system consent.exe dialog MUST NEVER auto-inherit.
    let uac_dialog = DialogInfo {
        window_id: uac_win.window_id,
        canonical_id: uac_win.canonical_id.clone(),
        owner_window_id: Some(parent.window_id),
        pid: uac_win.pid,
        app_name: "consent.exe".into(),
        title: "User Account Control".into(),
        class_name: "#32770".into(),
        kind: DialogKind::ConfirmDialog,
        is_elevated: Some(false),
        is_system_dialog: false,
        eligible_for_inheritance: false,
        denial_reason: None,
    };
    assert!(matches!(
        engine.inherit_dialog("agent-d", parent.window_id, &uac_dialog, &uac_win, None),
        Err(CoreError::DialogInheritanceDenied { .. })
    ));
}

#[test]
fn abnormal_exit_closed_window_cleanup_and_lease_expiry() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let win = sample_window(0x700, 33, 9999, "app.exe");
    let c = engine.create_cursor("agent-x", None, None, None).unwrap();
    engine
        .acquire_window("agent-x", &win, Some(&c.cursor_id))
        .unwrap();
    engine
        .acquire_resource(
            "agent-x",
            ResourceKind::AppSession {
                app_name: "app.exe".into(),
            },
            LockMode::ExclusiveWrite,
        )
        .unwrap();
    engine.apply_cursor_update(
        &c.cursor_id,
        None,
        &InputAction::MouseDown {
            x: 20,
            y: 20,
            button: MouseButton::Left,
        },
        "drag",
    );

    // Closed window mid-drag releases window lock & held button/drag state.
    let win_rels = engine.cleanup_closed_window(win.window_id);
    assert_eq!(win_rels.len(), 1);
    assert_eq!(win_rels[0].pressed_buttons, vec![MouseButton::Left]);
    assert_eq!(engine.owner_of(win.window_id), None);

    // Abnormal agent exit releases remaining locks & destroys cursor.
    let _ = engine.cleanup_agent("agent-x", "disconnect");
    assert!(engine.cursors().is_empty());
    assert!(engine.list_locks().is_empty());

    let evs = engine.events_since(None, 100);
    assert!(evs
        .iter()
        .any(|e| matches!(e.event, EngineEvent::TaskStopped { .. })));

    // Lease expiry cleans up stale agents automatically.
    let c2 = engine.create_cursor("agent-stale", None, None, None).unwrap();
    engine
        .acquire_window("agent-stale", &win, Some(&c2.cursor_id))
        .unwrap();
    let future_ms = EngineState::now_ms() + 120_000;
    let expired = engine.expire_stale_agents(future_ms, 60_000);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].0, "agent-stale");
    assert!(engine.list_locks().is_empty());
}

#[test]
fn phase4_image_diff_detects_changed_regions_ssim_and_noop() {
    use crunch_mouse_core::{compute_image_diff, draw_diff_overlay_rgba};

    let (w, h) = (64u32, 64u32);
    let before = vec![40u8; (w * h * 4) as usize];
    let mut after = before.clone();

    // Identical frames -> no meaningful change, SSIM == 1.0, zero regions.
    let same = compute_image_diff(&before, &after, w, h).unwrap();
    assert!(!same.meaningful_change);
    assert_eq!(same.changed_pixels, 0);
    assert!(same.changed_regions.is_empty());
    assert!((same.ssim - 1.0).abs() < 1e-6);

    // Paint a bright 16x16 square at (16, 16)..(32, 32).
    for y in 16..32u32 {
        for x in 16..32u32 {
            let i = ((y * w + x) * 4) as usize;
            after[i] = 240;
            after[i + 1] = 200;
            after[i + 2] = 60;
            after[i + 3] = 255;
        }
    }
    let diff = compute_image_diff(&before, &after, w, h).unwrap();
    assert!(diff.meaningful_change);
    assert_eq!(diff.changed_pixels, 256);
    assert!(diff.diff_ratio > 0.05);
    assert!(diff.ssim < 0.99);
    assert_eq!(diff.changed_regions.len(), 1);
    let r = diff.changed_regions[0];
    assert_eq!((r.left, r.top, r.right, r.bottom), (16, 16, 32, 32));
    assert_eq!((r.width, r.height, r.cx, r.cy, r.changed_pixels), (16, 16, 24, 24, 256));

    // Overlay draws magenta outline pixels on the changed region border.
    draw_diff_overlay_rgba(&mut after, w, h, &diff.changed_regions);
    let top_left = ((16 * w + 16) * 4) as usize;
    assert_eq!((after[top_left], after[top_left + 1], after[top_left + 2]), (255, 40, 200));
}

#[test]
fn image_diff_clusters_three_circles_accurately_and_filters_noise() {
    use crunch_mouse_core::compute_image_diff;

    let (w, h) = (400u32, 300u32);
    let before = [20u8, 24, 30, 255].repeat((w * h) as usize);
    let mut after = before.clone();

    let paint_circle = |buf: &mut [u8], cx: i32, cy: i32, r: i32, rgb: [u8; 3]| {
        for y in (cy - r).max(0)..=(cy + r).min(h as i32 - 1) {
            for x in (cx - r).max(0)..=(cx + r).min(w as i32 - 1) {
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy <= r * r {
                    let i = ((y as u32 * w + x as u32) * 4) as usize;
                    buf[i] = rgb[0];
                    buf[i + 1] = rgb[1];
                    buf[i + 2] = rgb[2];
                    buf[i + 3] = 255;
                }
            }
        }
    };

    // Three distinct targets (largest -> smallest) plus tiny 3x3 = 9px noise (< 16px threshold).
    paint_circle(&mut after, 95, 85, 24, [240, 80, 60]);
    paint_circle(&mut after, 250, 145, 18, [80, 220, 120]);
    paint_circle(&mut after, 340, 235, 12, [90, 170, 250]);
    for y in 10..13u32 {
        for x in 10..13u32 {
            let i = ((y * w + x) * 4) as usize;
            after[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }

    let diff = compute_image_diff(&before, &after, w, h).unwrap();
    assert!(diff.meaningful_change);
    assert_eq!(
        diff.changed_regions.len(),
        3,
        "expected exactly 3 clustered circles (excluding 9px noise), got {:?}",
        diff.changed_regions
    );

    // Sorted by changed_pixels descending: r=24 -> r=18 -> r=12.
    assert!(diff.changed_regions[0].changed_pixels > diff.changed_regions[1].changed_pixels);
    assert!(diff.changed_regions[1].changed_pixels > diff.changed_regions[2].changed_pixels);

    let expected_centers = [(95u32, 85u32), (250, 145), (340, 235)];
    for (region, (ex, ey)) in diff.changed_regions.iter().zip(expected_centers) {
        assert!(
            region.cx.abs_diff(ex) <= 2 && region.cy.abs_diff(ey) <= 2,
            "region center ({}, {}) drifted from expected ({ex}, {ey}): {region:?}",
            region.cx,
            region.cy
        );
        assert_eq!(region.width, region.right - region.left);
        assert_eq!(region.height, region.bottom - region.top);
    }
}

#[test]
fn phase4_adapter_registry_matches_window_and_prioritizes_over_win32() {
    use std::sync::Arc;
    use crunch_mouse_core::{AdapterInfo, AdapterRegistry, AppAdapter, AppAdapterBackend};

    struct DummyBlenderAdapter;
    impl AppAdapter for DummyBlenderAdapter {
        fn info(&self) -> AdapterInfo {
            AdapterInfo {
                adapter_id: "blender_mock".into(),
                name: "Blender Mock".into(),
                matched_apps: vec!["blender.exe".into()],
                endpoint: Some("http://127.0.0.1:9999/rpc".into()),
                non_interfering: true,
                supported_ops: vec![AllowedOp::Click, AllowedOp::TypeText],
                semantic_actions: vec!["select_object".into()],
            }
        }
        fn execute(
            &self,
            _window: &WindowInfo,
            _action: &InputAction,
        ) -> Result<ExecutionOutcome, CoreError> {
            Ok(ExecutionOutcome {
                backend: BackendKind::AppAdapter,
                dispatched: true,
                verification: VerificationStatus::Verified {
                    evidence: "blender_mock_ok".into(),
                },
                side_effects: SideEffectReport {
                    dispatched_to_target: true,
                    may_have_executed: true,
                    ..Default::default()
                },
                latency_ms: 0.2,
                diff: None,
            })
        }
    }

    let reg = Arc::new(AdapterRegistry::new());
    reg.register(Arc::new(DummyBlenderAdapter));
    assert_eq!(reg.list().len(), 1);

    let blender_win = sample_window(0x900, 50, 1234, "blender.exe");
    let notepad_win = sample_window(0x901, 51, 1234, "notepad.exe");
    let click = InputAction::Click {
        x: 10,
        y: 10,
        button: MouseButton::Left,
    };

    let win32_calls = Arc::new(AtomicUsize::new(0));
    let backends: Vec<Box<dyn InputBackend>> = vec![
        Box::new(MockBackend {
            kind: BackendKind::Win32Message,
            non_interfering: true,
            succeeds: true,
            may_have_executed: true,
            calls: Arc::clone(&win32_calls),
        }),
        Box::new(AppAdapterBackend::new(Arc::clone(&reg))),
    ];

    // Blender window MUST select AppAdapter over Win32Message!
    let out = BackendSelector::execute_with_fallback(
        &backends,
        OperationMode::StrictIsolated,
        &blender_win,
        &click,
    )
    .unwrap();
    assert_eq!(out.backend, BackendKind::AppAdapter);
    assert_eq!(win32_calls.load(Ordering::SeqCst), 0);

    // Non-matching app (notepad.exe) falls straight through to Win32Message!
    let out2 = BackendSelector::execute_with_fallback(
        &backends,
        OperationMode::StrictIsolated,
        &notepad_win,
        &click,
    )
    .unwrap();
    assert_eq!(out2.backend, BackendKind::Win32Message);
    assert_eq!(win32_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cursor_position_and_visibility_lifecycle_across_assign_handoff_and_unassign() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);

    // Window with distinct non-zero client_rect (108..592, 138..492) -> center (350, 315).
    let win = sample_window(0xA100, 77, 5000, "editor.exe");
    let expected_center = PointI32::new(
        win.client_rect.left + win.client_rect.width() / 2,
        win.client_rect.top + win.client_rect.height() / 2,
    );

    // 1. assign_window creates cursor centered in client_rect and visible = true.
    let cur_a = engine
        .assign_window("agent-a", &win, Some("t1".into()), None, None, None, true)
        .unwrap();
    assert!(cur_a.visible, "assigned cursor must be visible");
    assert_eq!(cur_a.target_window, Some(win.window_id));
    assert_eq!(
        cur_a.position, expected_center,
        "assign_window must center cursor in client_rect"
    );

    // 2. assign_window falls back to window_rect center when client_rect has zero/negative size.
    let mut empty_client_win = sample_window(0xA101, 78, 5001, "canvas.exe");
    empty_client_win.window_rect = RectI32::new(200, 300, 600, 700);
    empty_client_win.client_rect = RectI32::new(200, 300, 200, 300);
    let cur_c = engine
        .assign_window("agent-c", &empty_client_win, None, None, None, None, true)
        .unwrap();
    assert!(cur_c.visible);
    assert_eq!(cur_c.position, PointI32::new(400, 500));

    // 3. Move agent-a's cursor to a valid in-window coordinate, then handoff to agent-b.
    let in_window_pos = PointI32::new(win.client_rect.left + 80, win.client_rect.top + 90);
    engine.apply_cursor_update(
        &cur_a.cursor_id,
        Some(in_window_pos),
        &InputAction::Move { x: 80, y: 90 },
        "editing",
    );
    let (handoff1, _) = engine
        .handoff_window("agent-a", "agent-b", &win, Some("t2".into()), None, None, None)
        .unwrap();
    let old_a = engine.get_cursor(&cur_a.cursor_id).unwrap();
    assert_eq!(old_a.target_window, None);
    assert!(!old_a.visible, "handoff source cursor must be auto-hidden");

    let new_b = engine.get_cursor(&handoff1.to_cursor_id).unwrap();
    assert_eq!(new_b.target_window, Some(win.window_id));
    assert!(new_b.visible, "handoff destination cursor must be visible");
    assert_eq!(
        new_b.position, in_window_pos,
        "handoff destination should inherit valid in-window position"
    );

    // 4. Handoff when source cursor is outside window bounds falls back to window center
    //    and re-shows a previously hidden destination cursor (agent-a).
    engine.get_cursor_mut(&handoff1.to_cursor_id).unwrap().position = PointI32::new(0, 0);
    let (handoff2, _) = engine
        .handoff_window("agent-b", "agent-a", &win, Some("t3".into()), None, None, None)
        .unwrap();
    let old_b = engine.get_cursor(&handoff1.to_cursor_id).unwrap();
    assert_eq!(old_b.target_window, None);
    assert!(!old_b.visible, "agent-b cursor must be hidden after handoff");

    let reused_a = engine.get_cursor(&handoff2.to_cursor_id).unwrap();
    assert_eq!(reused_a.target_window, Some(win.window_id));
    assert!(reused_a.visible, "reused destination cursor must become visible");
    assert_eq!(
        reused_a.position, expected_center,
        "out-of-bounds source position must fall back to window center"
    );

    // 5. unassign_window clears target_window and hides the cursor.
    engine.unassign_window("agent-a", win.window_id).unwrap();
    let after_unassign = engine.get_cursor(&cur_a.cursor_id).unwrap();
    assert_eq!(after_unassign.target_window, None);
    assert!(
        !after_unassign.visible,
        "unassigned cursor must be auto-hidden"
    );

    // 6. Re-assigning the same agent to a window restores visible = true at window center.
    let reassigned = engine
        .assign_window("agent-a", &win, None, None, None, None, true)
        .unwrap();
    assert!(reassigned.visible);
    assert_eq!(reassigned.target_window, Some(win.window_id));
    assert_eq!(reassigned.position, expected_center);
}

#[test]
fn strict_isolated_human_input_on_other_window_never_pauses_background_ai() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    engine.set_default_resume_policy(ResumePolicy::AutoAfterIdleMs { idle_ms: 400 });

    let chrome_win = sample_window(0x2000, 100, 5000, "chrome.exe");
    let dialog_win = sample_window(0x2001, 100, 5000, "chrome.exe");
    let cur = engine
        .assign_window("othello-ai", &chrome_win, None, None, None, None, true)
        .unwrap();
    let targets = vec![
        (
            "othello-ai".to_string(),
            AcquiredWindowTarget {
                window_id: chrome_win.window_id,
                window_rect: chrome_win.window_rect,
                visible: true,
                minimized: false,
            },
        ),
        (
            "othello-ai".to_string(),
            AcquiredWindowTarget {
                window_id: dialog_win.window_id,
                window_rect: dialog_win.window_rect,
                visible: true,
                minimized: false,
            },
        ),
    ];

    let other_app_hwnd = 0x9999u64;

    // Baseline sample while user is working in an unrelated foreground app.
    let t0 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 100,
            foreground_hwnd: other_app_hwnd,
            cursor_pos: PointI32::new(250, 250),
            cursor_root_hwnd: other_app_hwnd,
            sampled_at_ms: 1_000,
            ..Default::default()
        },
        &targets,
    );
    assert!(t0.is_empty());

    // User furiously clicks & moves mouse inside overlapping coordinates (260, 260) in another app
    // while Chrome (board-ai) sits behind it -> MUST NOT pause board-ai!
    for step in 1..=5u32 {
        let tr = engine.process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100 + step * 50,
                foreground_hwnd: other_app_hwnd,
                cursor_pos: PointI32::new(250 + (step as i32) * 10, 260),
                cursor_root_hwnd: other_app_hwnd,
                sampled_at_ms: 1_000 + u64::from(step) * 50,
                ..Default::default()
            },
            &targets,
        );
        assert!(
            tr.is_empty(),
            "unrelated window input must NEVER pause background AI in STRICT_ISOLATED"
        );
    }
    let click = InputAction::Click {
        x: 100,
        y: 100,
        button: MouseButton::Left,
    };
    assert!(engine
        .authorize_action("othello-ai", &cur.cursor_id, &chrome_win, &click, None)
        .is_ok());

    // Now human directly clicks an owned dialog of the agent -> MUST pause!
    let t_pause = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 500,
            foreground_hwnd: other_app_hwnd,
            cursor_pos: PointI32::new(300, 300),
            cursor_root_hwnd: dialog_win.hwnd,
            mouse_button_active: Some(true),
            sampled_at_ms: 2_000,
            ..Default::default()
        },
        &targets,
    );
    assert!(matches!(
        t_pause.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    // Human returns to the unrelated foreground app and keeps clicking for >= 400ms -> agent AutoResumes!
    let t_resume = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 950,
            foreground_hwnd: other_app_hwnd,
            cursor_pos: PointI32::new(310, 310),
            cursor_root_hwnd: other_app_hwnd,
            sampled_at_ms: 2_500,
            ..Default::default()
        },
        &targets,
    );
    assert!(matches!(
        t_resume.as_slice(),
        [PreemptionTransition::AutoResumed { .. }]
    ));
    assert!(engine
        .authorize_action("othello-ai", &cur.cursor_id, &chrome_win, &click, None)
        .is_ok());
}

#[test]
fn strict_isolated_mouse_move_on_other_window_ignores_foreground_target_while_keyboard_and_target_cursor_pause() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    engine.set_default_resume_policy(ResumePolicy::ExplicitResume);

    let calc_win = sample_window(0x3000, 120, 6000, "ApplicationFrameHost.exe");
    let cur = engine
        .assign_window("calc-ai", &calc_win, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "calc-ai".to_string(),
        AcquiredWindowTarget {
            window_id: calc_win.window_id,
            window_rect: calc_win.window_rect,
            visible: true,
            minimized: false,
        },
    )];
    let chrome_hwnd = 0x8888u64;

    // Baseline: UWP Calculator just self-activated as foreground, while user's cursor is over Chrome.
    let t0 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 100,
            foreground_hwnd: calc_win.hwnd,
            cursor_pos: PointI32::new(800, 400),
            cursor_root_hwnd: chrome_hwnd,
            sampled_at_ms: 1_000,
            ..Default::default()
        },
        &targets,
    );
    assert!(t0.is_empty());

    // 1. User moves physical mouse over Chrome while Calculator is foreground -> MUST NOT false-pause!
    let t1 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 150,
            foreground_hwnd: calc_win.hwnd,
            cursor_pos: PointI32::new(840, 420),
            cursor_root_hwnd: chrome_hwnd,
            sampled_at_ms: 1_050,
            ..Default::default()
        },
        &targets,
    );
    assert!(
        t1.is_empty(),
        "mouse movement over another window must NOT pause agent even when target is foreground"
    );

    // 2. Cursor stays stationary over Chrome, user types on keyboard while Calculator is foreground -> MUST pause!
    let t2 = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 220,
            foreground_hwnd: calc_win.hwnd,
            cursor_pos: PointI32::new(840, 420),
            cursor_root_hwnd: chrome_hwnd,
            sampled_at_ms: 1_120,
            ..Default::default()
        },
        &targets,
    );
    assert!(
        matches!(t2.as_slice(), [PreemptionTransition::PausedByHuman { .. }]),
        "keyboard input while target window is foreground must pause agent"
    );

    engine.resume_agent("calc-ai").unwrap();
    assert_eq!(
        engine.get_cursor(&cur.cursor_id).unwrap().status,
        CursorStatus::Idle
    );

    // 3. Simply passing/hovering physical cursor across Calculator (no click/wheel/key) -> MUST NOT pause!
    let t3_hover = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 300,
            foreground_hwnd: chrome_hwnd,
            cursor_pos: PointI32::new(250, 250),
            cursor_root_hwnd: calc_win.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 1_200,
        },
        &targets,
    );
    assert!(
        t3_hover.is_empty(),
        "passing hover movement across target window without click/wheel/key must NOT pause agent"
    );

    // 4. Physical mouse click directly on Calculator (even if Chrome is foreground) -> MUST pause!
    let t4_click = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 350,
            foreground_hwnd: chrome_hwnd,
            cursor_pos: PointI32::new(255, 255),
            cursor_root_hwnd: calc_win.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(true),
            sampled_at_ms: 1_250,
        },
        &targets,
    );
    assert!(
        matches!(
            t4_click.as_slice(),
            [PreemptionTransition::PausedByHuman { .. }]
        ),
        "physical click directly on target window must pause agent"
    );
}

#[test]
fn strict_isolated_hover_pass_through_never_pauses_while_click_wheel_fg_key_pause_and_auto_resume_in_2s() {
    assert_eq!(
        ResumePolicy::default(),
        ResumePolicy::AutoAfterIdleMs { idle_ms: 2_000 }
    );

    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let chrome = sample_window(0x4300, 143, 7300, "chrome.exe");
    let cur = engine
        .assign_window("aim-ai", &chrome, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "aim-ai".to_string(),
        AcquiredWindowTarget {
            window_id: chrome.window_id,
            window_rect: chrome.window_rect,
            visible: true,
            minimized: false,
        },
    )];

    // Baseline: maximized Chrome is foreground after an AI click.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(200, 200),
                cursor_root_hwnd: chrome.hwnd,
                keyboard_active: Some(false),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000,
            },
            &targets,
        )
        .is_empty());

    // 1. User moves physical mouse across maximized foreground Chrome to reach another monitor
    //    (hover only: mouse_button_active == Some(false), keyboard_active == Some(false)) -> MUST NOT pause!
    for step in 1..=5u32 {
        let tr = engine.process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100 + step * 30,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(200 + (step as i32) * 80, 220),
                cursor_root_hwnd: chrome.hwnd,
                keyboard_active: Some(false),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000 + u64::from(step) * 30,
            },
            &targets,
        );
        assert!(
            tr.is_empty(),
            "hover movement across maximized target window must NOT pause agent"
        );
    }

    // 2. Mouse wheel over target window (!cursor_moved, input_changed, !keyboard) -> MUST pause immediately!
    let wheel_pause = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 400,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(600, 220),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 2_000,
        },
        &targets,
    );
    assert!(matches!(
        wheel_pause.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    // 3. Hovering cursor away while paused does NOT extend the 2s timer; after 2_000ms idle
    //    (even while maximized Chrome stays foreground), agent auto-resumes!
    let hover_while_paused = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 500,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(720, 220),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 3_000,
        },
        &targets,
    );
    assert!(hover_while_paused.is_empty());

    let auto_resumed = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 500,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(720, 220),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 4_000,
        },
        &targets,
    );
    assert!(
        matches!(
            auto_resumed.as_slice(),
            [PreemptionTransition::AutoResumed { idle_ms: 2_000, .. }]
        ),
        "agent must auto-resume after default 2_000ms idle once human releases input"
    );

    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };
    assert!(engine
        .authorize_action("aim-ai", &cur.cursor_id, &chrome, &click, None)
        .is_ok());

    // 4. Physical mouse click on target pauses immediately and auto-resumes after 2_000ms idle.
    let click_pause = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 600,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(725, 225),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(true),
            sampled_at_ms: 5_000,
        },
        &targets,
    );
    assert!(matches!(
        click_pause.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    // Not yet resumed at 1_999ms.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 600,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(725, 225),
                cursor_root_hwnd: chrome.hwnd,
                keyboard_active: Some(false),
                mouse_button_active: Some(false),
                sampled_at_ms: 6_999,
            },
            &targets,
        )
        .is_empty());

    // Resumed at 2_000ms.
    let resumed_after_click = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 600,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(725, 225),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 7_000,
        },
        &targets,
    );
    assert!(matches!(
        resumed_after_click.as_slice(),
        [PreemptionTransition::AutoResumed { idle_ms: 2_000, .. }]
    ));
}

#[test]
fn idle_stuck_keyboard_active_without_input_change_never_pauses_or_blocks_2s_auto_resume() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let chrome = sample_window(0x4400, 144, 7400, "chrome.exe");
    let cur = engine
        .assign_window("aim-ai", &chrome, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "aim-ai".to_string(),
        AcquiredWindowTarget {
            window_id: chrome.window_id,
            window_rect: chrome.window_rect,
            visible: true,
            minimized: false,
        },
    )];

    // Baseline: target window is already foreground; OS input tick is stationary at 500.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 500,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(100, 100),
                cursor_root_hwnd: 0x9999,
                keyboard_active: Some(true),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000,
            },
            &targets,
        )
        .is_empty());

    // Even if a stuck/IME VK reports keyboard_active == Some(true) every 50ms while
    // GetLastInputInfo does NOT advance (`!input_changed`), agent MUST NOT pause!
    for step in 1..=10u64 {
        let tr = engine.process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 500,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(100, 100),
                cursor_root_hwnd: 0x9999,
                keyboard_active: Some(true),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000 + step * 50,
            },
            &targets,
        );
        assert!(
            tr.is_empty(),
            "keyboard_active == Some(true) without input_changed must NEVER pause agent"
        );
    }

    // Real physical click pauses immediately.
    let paused = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 900,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(250, 250),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(true),
            mouse_button_active: Some(true),
            sampled_at_ms: 2_000,
        },
        &targets,
    );
    assert!(matches!(
        paused.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    // Human releases mouse and stays idle (`last_input_tick_ms` remains 900).
    // Even if keyboard_active stays Some(true), timer must NOT be extended and agent auto-resumes at 2_000ms!
    for step in 1..=39u64 {
        let tr = engine.process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 900,
                foreground_hwnd: chrome.hwnd,
                cursor_pos: PointI32::new(250, 250),
                cursor_root_hwnd: chrome.hwnd,
                keyboard_active: Some(true),
                mouse_button_active: Some(false),
                sampled_at_ms: 2_000 + step * 50,
            },
            &targets,
        );
        assert!(tr.is_empty());
    }

    let resumed = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 900,
            foreground_hwnd: chrome.hwnd,
            cursor_pos: PointI32::new(250, 250),
            cursor_root_hwnd: chrome.hwnd,
            keyboard_active: Some(true),
            mouse_button_active: Some(false),
            sampled_at_ms: 4_000,
        },
        &targets,
    );
    assert!(
        matches!(
            resumed.as_slice(),
            [PreemptionTransition::AutoResumed { idle_ms: 2_000, .. }]
        ),
        "idle stuck keyboard_active without input_changed must not block 2s auto-resume"
    );

    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };
    assert!(engine
        .authorize_action("aim-ai", &cur.cursor_id, &chrome, &click, None)
        .is_ok());
}

#[test]
fn unrelated_window_click_wheel_and_focus_transition_never_false_pause_owned_agent() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    engine.set_default_resume_policy(ResumePolicy::ExplicitResume);

    let aim_chrome = sample_window(0x4000, 140, 7000, "chrome.exe");
    let _cur = engine
        .assign_window("aim-ai", &aim_chrome, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "aim-ai".to_string(),
        AcquiredWindowTarget {
            window_id: aim_chrome.window_id,
            window_rect: aim_chrome.window_rect,
            visible: true,
            minimized: false,
        },
    )];
    let crunch_code_hwnd = 0x7777u64;

    // Baseline: user is working in Crunch Code on the main monitor.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100,
                foreground_hwnd: crunch_code_hwnd,
                cursor_pos: PointI32::new(500, 500),
                cursor_root_hwnd: crunch_code_hwnd,
                keyboard_active: Some(false),
                sampled_at_ms: 1_000,
                ..Default::default()
            },
            &targets,
        )
        .is_empty());

    // 1. User types in Crunch Code while Crunch Code is foreground -> MUST NOT pause aim-ai.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 140,
                foreground_hwnd: crunch_code_hwnd,
                cursor_pos: PointI32::new(500, 500),
                cursor_root_hwnd: crunch_code_hwnd,
                keyboard_active: Some(true),
                sampled_at_ms: 1_040,
                ..Default::default()
            },
            &targets,
        )
        .is_empty());

    // 2. Focus-transition race: user typed in Crunch Code right as AI click caused Aim Trainer
    //    Chrome to self-activate during the same 50ms poll -> MUST NOT false-pause aim-ai!
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 190,
                foreground_hwnd: aim_chrome.hwnd,
                cursor_pos: PointI32::new(500, 500),
                cursor_root_hwnd: crunch_code_hwnd,
                keyboard_active: Some(true),
                sampled_at_ms: 1_090,
                ..Default::default()
            },
            &targets,
        )
        .is_empty());

    // 3. Aim Trainer Chrome is now foreground, user clicks or scrolls mouse wheel on Crunch Code
    //    without moving cursor_pos (keyboard_active == Some(false)) -> MUST NOT false-pause aim-ai!
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 240,
                foreground_hwnd: aim_chrome.hwnd,
                cursor_pos: PointI32::new(500, 500),
                cursor_root_hwnd: crunch_code_hwnd,
                keyboard_active: Some(false),
                sampled_at_ms: 1_140,
                ..Default::default()
            },
            &targets,
        )
        .is_empty());

    // 4. Genuine keyboard input while Aim Trainer Chrome was already foreground -> MUST pause!
    let paused_kbd = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 300,
            foreground_hwnd: aim_chrome.hwnd,
            cursor_pos: PointI32::new(500, 500),
            cursor_root_hwnd: crunch_code_hwnd,
            keyboard_active: Some(true),
            sampled_at_ms: 1_200,
            ..Default::default()
        },
        &targets,
    );
    assert!(matches!(
        paused_kbd.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    engine.resume_agent("aim-ai").unwrap();

    // 5. Physical mouse click directly over Aim Trainer Chrome -> MUST pause immediately!
    let paused_mouse = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 360,
            foreground_hwnd: crunch_code_hwnd,
            cursor_pos: PointI32::new(2600, 300),
            cursor_root_hwnd: aim_chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(true),
            sampled_at_ms: 1_260,
        },
        &targets,
    );
    assert!(matches!(
        paused_mouse.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));
}

#[test]
fn unassigned_to_reassigned_baseline_sync_prevents_immediate_false_pause() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    let win = sample_window(0x4100, 141, 7100, "chrome.exe");
    let _cur = engine
        .assign_window("rebind-ai", &win, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "rebind-ai".to_string(),
        AcquiredWindowTarget {
            window_id: win.window_id,
            window_rect: win.window_rect,
            visible: true,
            minimized: false,
        },
    )];

    // Prior session recorded an older input tick & cursor position.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100,
                foreground_hwnd: win.hwnd,
                cursor_pos: PointI32::new(10, 10),
                cursor_root_hwnd: win.hwnd,
                keyboard_active: Some(false),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000,
            },
            &targets,
        )
        .is_empty());

    // Window is unassigned; monitor resets baseline while no windows are acquired.
    engine.unassign_window("rebind-ai", win.window_id).unwrap();
    engine.reset_human_baseline();

    // Later, after human activity bumped last_input_tick_ms to 9_999 and moved the mouse onto
    // win.hwnd, the agent re-assigns the window. First monitor poll syncs baseline only.
    let cur2 = engine
        .assign_window("rebind-ai", &win, None, None, None, None, true)
        .unwrap();
    let fresh = HumanActivitySample {
        last_input_tick_ms: 9_999,
        foreground_hwnd: win.hwnd,
        cursor_pos: PointI32::new(2600, 300),
        cursor_root_hwnd: win.hwnd,
        keyboard_active: Some(true),
        mouse_button_active: Some(false),
        sampled_at_ms: 50_000,
    };
    engine.sync_human_baseline(fresh);

    // Next poll with no new human activity must NOT trigger a 31ms immediate false pause!
    let tr = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 9_999,
            foreground_hwnd: win.hwnd,
            cursor_pos: PointI32::new(2600, 300),
            cursor_root_hwnd: win.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(false),
            sampled_at_ms: 50_050,
        },
        &targets,
    );
    assert!(tr.is_empty(), "baseline sync must prevent immediate false pause");
    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };
    assert!(engine
        .authorize_action("rebind-ai", &cur2.cursor_id, &win, &click, None)
        .is_ok());
}

#[test]
fn stationary_cursor_on_background_target_ignores_other_window_typing_and_does_not_extend_timer() {
    let mut engine = EngineState::new(OperationMode::StrictIsolated);
    engine.set_default_resume_policy(ResumePolicy::AutoAfterIdleMs { idle_ms: 400 });

    let aim_chrome = sample_window(0x4200, 142, 7200, "chrome.exe");
    let cur = engine
        .assign_window("aim-ai", &aim_chrome, None, None, None, None, true)
        .unwrap();
    let targets = vec![(
        "aim-ai".to_string(),
        AcquiredWindowTarget {
            window_id: aim_chrome.window_id,
            window_rect: aim_chrome.window_rect,
            visible: true,
            minimized: false,
        },
    )];
    let other_hwnd = 0x7777u64;

    // Baseline: cursor is parked over background Aim Trainer while Crunch Code is foreground.
    assert!(engine
        .process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100,
                foreground_hwnd: other_hwnd,
                cursor_pos: PointI32::new(2600, 300),
                cursor_root_hwnd: aim_chrome.hwnd,
                keyboard_active: Some(false),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000,
            },
            &targets,
        )
        .is_empty());

    // 1. User types continuously in Crunch Code while mouse stays stationary on Aim Trainer -> MUST NOT pause!
    for step in 1..=5u32 {
        let tr = engine.process_human_sample(
            HumanActivitySample {
                last_input_tick_ms: 100 + step * 50,
                foreground_hwnd: other_hwnd,
                cursor_pos: PointI32::new(2600, 300),
                cursor_root_hwnd: aim_chrome.hwnd,
                keyboard_active: Some(true),
                mouse_button_active: Some(false),
                sampled_at_ms: 1_000 + u64::from(step) * 50,
            },
            &targets,
        );
        assert!(
            tr.is_empty(),
            "typing in another foreground window with stationary cursor on background target must not pause"
        );
    }

    // 2. Real mouse click on Aim Trainer pauses immediately.
    let paused = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 500,
            foreground_hwnd: other_hwnd,
            cursor_pos: PointI32::new(2600, 300),
            cursor_root_hwnd: aim_chrome.hwnd,
            keyboard_active: Some(false),
            mouse_button_active: Some(true),
            sampled_at_ms: 2_000,
        },
        &targets,
    );
    assert!(matches!(
        paused.as_slice(),
        [PreemptionTransition::PausedByHuman { .. }]
    ));

    // 3. User resumes typing in Crunch Code with cursor still parked on Aim Trainer ->
    //    must NOT extend last_human_activity_ms, so AutoAfterIdleMs(400ms) still auto-resumes!
    let mid = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 700,
            foreground_hwnd: other_hwnd,
            cursor_pos: PointI32::new(2600, 300),
            cursor_root_hwnd: aim_chrome.hwnd,
            keyboard_active: Some(true),
            mouse_button_active: Some(false),
            sampled_at_ms: 2_200,
        },
        &targets,
    );
    assert!(mid.is_empty());

    let resumed = engine.process_human_sample(
        HumanActivitySample {
            last_input_tick_ms: 950,
            foreground_hwnd: other_hwnd,
            cursor_pos: PointI32::new(2600, 300),
            cursor_root_hwnd: aim_chrome.hwnd,
            keyboard_active: Some(true),
            mouse_button_active: Some(false),
            sampled_at_ms: 2_450,
        },
        &targets,
    );
    assert!(
        matches!(resumed.as_slice(), [PreemptionTransition::AutoResumed { .. }]),
        "other-window typing must not extend human-pause timer"
    );
    let click = InputAction::Click {
        x: 50,
        y: 50,
        button: MouseButton::Left,
    };
    assert!(engine
        .authorize_action("aim-ai", &cur.cursor_id, &aim_chrome, &click, None)
        .is_ok());
}

#[test]
fn cross_platform_core_window_id_backends_permissions_human_and_boundary() {
    use crunch_mouse_core::{
        default_denied_apps, os_runtime_boundary_for_platform, HumanPreemptionTracker,
        UNKNOWN_CURSOR_POS,
    };

    // 1. WindowId supports cross-platform prefixes while keeping canonical win: compatibility.
    let wid = WindowId::from_native(0x2a0_0005, 9001, 42_000_000);
    assert_eq!(wid.native_id(), 0x2a0_0005);
    assert_eq!(wid.canonical(), "win:2a00005:9001:42000000");
    assert_eq!(wid.canonical_with_prefix("x11"), "x11:2a00005:9001:42000000");
    assert_eq!(wid.canonical_with_prefix("mac"), "mac:2a00005:9001:42000000");
    assert_eq!("x11:2a00005:9001:42000000".parse::<WindowId>().unwrap(), wid);
    assert_eq!("mac:2a00005:9001:42000000".parse::<WindowId>().unwrap(), wid);
    assert_eq!("way:2a00005:9001:42000000".parse::<WindowId>().unwrap(), wid);
    assert!("bogus:2a00005:9001:42000000".parse::<WindowId>().is_err());

    // 2. BackendKind non-interfering & isolation capabilities across OSes.
    assert!(BackendKind::AtSpi2.is_non_interfering());
    assert!(BackendKind::AtSpi2.supports_strict_isolated());
    assert!(BackendKind::VirtualDisplayInput.supports_virtual_display());
    assert!(BackendKind::MacAx.supports_strict_isolated());
    assert!(!BackendKind::WaylandEi.is_non_interfering());
    assert!(!BackendKind::WaylandEi.supports_strict_isolated());
    assert!(!BackendKind::QuartzEvent.is_non_interfering());
    assert!(!BackendKind::QuartzEvent.supports_strict_isolated());
    // Pid-targeted keyboard posting never touches the shared pointer or focus.
    assert!(BackendKind::QuartzPostToPid.is_non_interfering());
    assert!(BackendKind::QuartzPostToPid.supports_strict_isolated());
    assert!(!BackendKind::QuartzPostToPid.supports_virtual_display());

    // 3. Default denied apps include Windows, Linux, and macOS privilege/auth processes.
    let perms = AgentPermissions::default();
    assert!(!default_denied_apps().is_empty());
    assert!(!perms.allows_app("consent.exe"));
    assert!(!perms.allows_app("pkexec"));
    assert!(!perms.allows_app("polkit-gnome-authentication-agent-1"));
    assert!(!perms.allows_app("SecurityAgent"));
    assert!(!perms.allows_app("loginwindow"));
    assert!(perms.allows_app("firefox"));

    // 4. HumanActivitySample handles Wayland / headless samples with unknown focus & pointer.
    let sample = HumanActivitySample::from_platform(100, None, None, None, 1_000);
    assert_eq!(sample.foreground_window(), None);
    assert_eq!(sample.cursor_root_window(), None);
    assert_eq!(sample.cursor_position(), None);
    assert_eq!(sample.cursor_pos, UNKNOWN_CURSOR_POS);
    assert!(!sample.has_window_context());

    let mut tracker = HumanPreemptionTracker::new(ResumePolicy::default());
    let target = AcquiredWindowTarget {
        window_id: wid,
        window_rect: RectI32::new(0, 0, 800, 600),
        visible: true,
        minimized: false,
    };
    let t0 = tracker.evaluate_sample(sample, &[("a1".into(), target)]);
    assert!(t0.is_empty());
    let sample2 = HumanActivitySample::from_platform(200, None, None, None, 1_050);
    let t1 = tracker.evaluate_sample(sample2, &[("a1".into(), target)]);
    assert!(
        t1.is_empty(),
        "unknown pointer/focus context (e.g. Wayland) must not falsely pause agents"
    );

    // 5. OS runtime boundary text adapts per platform.
    let linux_b = os_runtime_boundary_for_platform("linux");
    assert!(linux_b.iter().any(|s| s.contains("AT-SPI2")));
    let mac_b = os_runtime_boundary_for_platform("macos");
    assert!(mac_b.iter().any(|s| s.contains("ScreenCaptureKit")));
}
