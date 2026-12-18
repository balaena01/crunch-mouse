#![cfg(windows)]

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Serializes in-process Win32 desktop / UIA / WGC / overlay integration tests so
/// concurrent test threads do not contend on shared COM/DWM/Z-order state within
/// one process (especially on headless CI runners).
fn serialize_win32_test() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

use crunch_mouse_core::{
    CaptureStatus, CaptureTarget, CharacterProfile, CoordinateSpace, CoreError, CursorColor,
    DialogInheritancePolicy, ElementAction, EngineEvent, HumanActivitySample, InputAction,
    KernelAgentStatus, KernelDecision, KernelGate, KernelMode, KernelRequest, KernelResource,
    LockMode, LockWaitPolicy, MouseButton, OperationMode, PointF64, PointI32, ResourceKind,
    ResumePolicy, VerificationStatus, WindowId,
};
use crunch_mouse_win32::{
    discover_kernel_binary, get_foreground_hwnd, CaptureOptions, LeanKernelGate, RuntimeConfig,
    TestOccluderWindow, TestWin32App, Win32Runtime,
};

#[test]
fn win32_background_input_uia_capture_and_non_interference() {
    let _serial = serialize_win32_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: false,
        enable_human_monitor: false,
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

#[test]
fn phase2_four_agents_concurrent_windows_and_lock_contention() {
    let _serial = serialize_win32_test();
    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    }));

    let mut apps = Vec::new();
    let mut wids = Vec::new();
    let mut cids = Vec::new();
    for i in 0..4 {
        let app = TestWin32App::spawn(
            &format!("crunch-mouse Parallel {i}"),
            120 + (i % 2) * 380,
            120 + (i / 2) * 300,
            340,
            260,
        )
        .expect("spawn parallel app");
        let wid = app.window_id().unwrap();
        let aid = format!("par-{i}");
        let c = runtime.create_cursor(&aid, None, None, None).unwrap();
        runtime
            .acquire_window(&aid, wid, Some(&c.cursor_id))
            .unwrap();
        apps.push(app);
        wids.push(wid);
        cids.push(c.cursor_id);
    }

    // Two agents competing for the same exclusive window lock -> rejected.
    assert!(matches!(
        runtime.acquire_window("par-1", wids[0], Some(&cids[1])),
        Err(CoreError::WindowAlreadyOwned { .. })
    ));

    // Concurrent SharedRead on a shared DisplayConfiguration resource is allowed.
    let shared_res = ResourceKind::DisplayConfiguration;
    runtime
        .acquire_resource("par-0", shared_res.clone(), LockMode::SharedRead, LockWaitPolicy::FailFast)
        .unwrap();
    runtime
        .acquire_resource("par-1", shared_res.clone(), LockMode::SharedRead, LockWaitPolicy::FailFast)
        .unwrap();

    // 4 agents concurrently operate their 4 independent windows!
    let mut handles = Vec::new();
    for i in 0..4 {
        let rt = Arc::clone(&runtime);
        let aid = format!("par-{i}");
        let cid = cids[i].clone();
        let wid = wids[i];
        handles.push(thread::spawn(move || {
            for k in 0..8 {
                rt.execute_action(
                    &aid,
                    &cid,
                    wid,
                    InputAction::Click {
                        x: 80 + k * 5,
                        y: 195,
                        button: MouseButton::Left,
                    },
                    None,
                    false,
                )
                .unwrap();
            }
            rt.execute_action(
                &aid,
                &cid,
                wid,
                InputAction::TypeText {
                    text: format!("Agent{i}-日本語"),
                    sensitive: false,
                },
                None,
                false,
            )
            .unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    thread::sleep(Duration::from_millis(60));

    let fg = get_foreground_hwnd();
    for (i, app) in apps.iter().enumerate() {
        assert_ne!(fg, app.hwnd(), "concurrent agent must never steal focus");
        let snap = app.snapshot();
        assert!(snap.left_clicks >= 8, "agent {i} clicks delivered");
        assert!(snap.edit_text.contains(&format!("Agent{i}-日本語")));
    }
}

#[test]
fn phase2_human_preemption_dialog_inheritance_target_close_and_wgc_pool() {
    let _serial = serialize_win32_test();
    let scratch_log = std::env::var("CRUNCH_SCRATCH")
        .map(|s| std::path::PathBuf::from(s).join("phase2_test_audit.jsonl"))
        .unwrap_or_else(|_| std::env::temp_dir().join("crunch_mouse_phase2_audit.jsonl"));
    let _ = std::fs::remove_file(&scratch_log);

    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        default_resume_policy: ResumePolicy::AutoAfterIdleMs { idle_ms: 400 },
        audit_log_path: Some(scratch_log.clone()),
        ..Default::default()
    });

    let mut app = TestWin32App::spawn("crunch-mouse P2 Lifecycle", 160, 160, 440, 360)
        .expect("spawn test app");
    let win = app.window_info().unwrap();
    let wid = win.window_id;
    let c = runtime.create_cursor("p2-agent", None, None, None).unwrap();
    runtime
        .acquire_window("p2-agent", wid, Some(&c.cursor_id))
        .unwrap();

    // 1. Pooled WGC capture: cold vs warm.
    let t_cold = Instant::now();
    let c1 = runtime
        .screenshot(
            "p2-agent",
            Some(&c.cursor_id),
            Some(wid),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .unwrap();
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let c1_method = match &c1.status {
        CaptureStatus::Captured { method } => method.as_str(),
        other => panic!("expected CaptureStatus::Captured for c1, got {other:?}"),
    };
    assert!(!c1.png_bytes.is_empty(), "c1 screenshot bytes must be non-empty");
    let used_print_window_fallback = c1_method.contains("print_window");
    if used_print_window_fallback {
        // Headless CI runners (no physical display / WGC) automatically fall back to PrintWindow.
        assert_eq!(
            runtime.wgc_pool_active_sessions(),
            0,
            "PrintWindow fallback should not leave an active WGC pool session"
        );
    } else {
        assert!(
            runtime.wgc_pool_active_sessions() >= 1,
            "WGC capture ({c1_method}) should keep an active pooled session"
        );
    }

    let t_warm = Instant::now();
    let c2 = runtime
        .screenshot(
            "p2-agent",
            Some(&c.cursor_id),
            Some(wid),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .unwrap();
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    assert!(matches!(c2.status, CaptureStatus::Captured { ref method } if method.contains("pooled") || method.contains("print_window")));
    assert!(!c2.png_bytes.is_empty(), "c2 screenshot bytes must be non-empty");
    if !used_print_window_fallback {
        assert!(
            warm_ms < cold_ms + 50.0,
            "warm capture ({warm_ms}ms) should be fast vs cold ({cold_ms}ms)"
        );
    }

    // 2. Action outcome verification (FR-012): real change -> Verified, no-op -> Unverified.
    let real_out = runtime
        .execute_action(
            "p2-agent",
            &c.cursor_id,
            wid,
            InputAction::TypeText {
                text: "VerifiedSecretTest".into(),
                sensitive: true,
            },
            None,
            true,
        )
        .unwrap();
    assert!(
        matches!(real_out.verification, VerificationStatus::Verified { .. }),
        "expected Verified on real text change, got {:?}",
        real_out.verification
    );

    let noop_out = runtime
        .execute_action(
            "p2-agent",
            &c.cursor_id,
            wid,
            InputAction::Move { x: 80, y: 200 },
            None,
            true,
        )
        .unwrap();
    assert!(
        matches!(noop_out.verification, VerificationStatus::Unverified { .. }),
        "expected Unverified on no-op move, got {:?}",
        noop_out.verification
    );

    // Confirm JSONL audit log wrote [REDACTED] and NEVER the sensitive plaintext.
    let audit_raw = std::fs::read_to_string(&scratch_log).expect("read jsonl audit log");
    assert!(audit_raw.contains("[REDACTED]"));
    assert!(!audit_raw.contains("VerifiedSecretTest"));
    let _ = std::fs::remove_file(&scratch_log);

    // 3. Owned dialog discovery & opt-in inheritance (FR-015).
    let dlg = app.spawn_owned_dialog("Confirm Action").unwrap();
    let dlg_wid = dlg.window_id().unwrap();
    let dialogs_disabled = runtime.list_dialogs(wid).unwrap();
    let found = dialogs_disabled
        .iter()
        .find(|d| d.window_id == dlg_wid)
        .expect("owned dialog discovered");
    assert!(!found.eligible_for_inheritance, "disabled by default");
    let live = runtime.resolve_window(dlg_wid).unwrap();
    // Rule out all other identity mismatches before expecting the live elevation guard.
    assert_ne!(wid, dlg_wid);
    assert_eq!(found.owner_window_id, Some(wid));
    assert_eq!(
        wid.process_start_time_100ns,
        dlg_wid.process_start_time_100ns
    );
    assert_eq!(wid.pid, live.pid);
    assert_eq!(found.pid, live.pid);
    assert_eq!(found.app_name, live.app_name);
    assert_eq!(found.class_name, live.class_name);
    assert_eq!(found.is_elevated, live.is_elevated);
    assert!(live.owner_agent.is_none());
    // Only a confirmed elevation has a definitive policy denial.
    let expected = match live.is_elevated {
        Some(false) => CoreError::DialogInheritanceDenied {
            parent_window: wid,
            dialog_window: dlg_wid,
            reason: "dialog inheritance is disabled (opt-in required)".into(),
        },
        Some(true) => CoreError::DialogInheritanceDenied {
            parent_window: wid,
            dialog_window: dlg_wid,
            reason: "elevated dialogs never inherit permissions automatically".into(),
        },
        None => CoreError::TargetMismatch,
    };
    assert_eq!(found.denial_reason, Some(expected.to_string()));
    let assert_denied = || {
        let locks = runtime.list_locks();
        let checks = runtime.kernel_status().checks_total;
        let err = runtime
            .inherit_dialog("p2-agent", wid, dlg_wid, None)
            .expect_err("a denied dialog must not be inherited");
        assert_eq!(err, expected, "live elevation: {:?}", live.is_elevated);
        assert_eq!(runtime.kernel_status().checks_total, checks);
        assert_eq!(runtime.list_locks(), locks);
        let after = runtime.resolve_window(dlg_wid).unwrap();
        assert_eq!(after.is_elevated, live.is_elevated);
        assert!(after.owner_agent.is_none());
    };
    assert_denied();

    runtime.set_dialog_policy(DialogInheritancePolicy {
        enabled: true,
        allow_owned_dialogs: true,
        allow_popup_menus: true,
    });
    if live.is_elevated != Some(false) {
        let dialogs_enabled = runtime.list_dialogs(wid).unwrap();
        let found_after = dialogs_enabled
            .iter()
            .find(|d| d.window_id == dlg_wid)
            .expect("owned dialog still discovered");
        assert!(!found_after.eligible_for_inheritance);
        assert_eq!(found_after.denial_reason, Some(expected.to_string()));
        assert_denied();
    } else {
        let inherited = runtime
            .inherit_dialog("p2-agent", wid, dlg_wid, None)
            .unwrap();
        assert_eq!(inherited.owner_agent.as_deref(), Some("p2-agent"));
    }
    drop(dlg);

    // 4. Deterministic human preemption -> PausedByHuman -> AutoAfterIdleMs resume (FR-018).
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 100,
        foreground_hwnd: 0,
        cursor_pos: PointI32::new(0, 0),
        cursor_root_hwnd: 0,
        sampled_at_ms: 1000,
        ..Default::default()
    });
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 200,
        foreground_hwnd: win.hwnd,
        cursor_pos: PointI32::new(win.window_rect.left + 50, win.window_rect.top + 50),
        cursor_root_hwnd: win.hwnd,
        mouse_button_active: Some(true),
        sampled_at_ms: 1100,
        ..Default::default()
    });
    assert!(matches!(
        runtime.execute_action(
            "p2-agent",
            &c.cursor_id,
            wid,
            InputAction::Move { x: 40, y: 200 },
            None,
            false
        ),
        Err(CoreError::PausedByHuman { .. })
    ));
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 200,
        foreground_hwnd: 0,
        cursor_pos: PointI32::new(win.window_rect.left + 50, win.window_rect.top + 50),
        cursor_root_hwnd: 0xDEAD,
        sampled_at_ms: 1700,
        ..Default::default()
    });
    assert!(runtime
        .execute_action(
            "p2-agent",
            &c.cursor_id,
            wid,
            InputAction::MouseDown {
                x: 100,
                y: 200,
                button: MouseButton::Left
            },
            None,
            false
        )
        .is_ok());

    // 5. Target window terminates mid-drag -> next call detects closure & cleans up locks/buttons (FR-019).
    app.close_now();
    let res_closed = runtime.execute_action(
        "p2-agent",
        &c.cursor_id,
        wid,
        InputAction::Move { x: 120, y: 210 },
        None,
        false,
    );
    assert!(matches!(res_closed, Err(CoreError::WindowNotFound { .. })));
    let st = runtime.get_state();
    assert!(
        !st.window_owners.iter().any(|(w, _)| *w == wid),
        "closed window ownership must be released"
    );
    let cur_after = st
        .cursors
        .iter()
        .find(|cur| cur.cursor_id == c.cursor_id)
        .unwrap();
    assert!(!cur_after.buttons.any_pressed(), "held mouse button must be cleared");
}

#[test]
fn phase3_lean4_kernel_rejects_all_seven_forbidden_cases() {
    let (gate, expected_mode): (Box<dyn KernelGate>, KernelMode) =
        if let Some(bin) = discover_kernel_binary(None) {
            (
                Box::new(
                    LeanKernelGate::spawn(bin, OperationMode::StrictIsolated)
                        .expect("spawn Lean 4 kernel"),
                ),
                KernelMode::Lean4,
            )
        } else {
            (
                Box::new(crunch_mouse_core::RustMirrorGate::new(
                    OperationMode::StrictIsolated,
                )),
                KernelMode::RustMirror,
            )
        };
    assert_eq!(gate.mode(), expected_mode);

    // Register agent-a (restricted to win:1) and agent-b (allow all).
    assert_eq!(
        gate.check_step(&KernelRequest::RegisterAgent {
            agent_id: "agent-a".into(),
            allow_all_windows: false,
            allowed_windows: vec!["win:1:1:1".into()],
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert_eq!(
        gate.check_step(&KernelRequest::RegisterAgent {
            agent_id: "agent-b".into(),
            allow_all_windows: true,
            allowed_windows: vec![],
        })
        .unwrap(),
        KernelDecision::Accept
    );

    // 1. No double exclusive acquire.
    assert_eq!(
        gate.check_step(&KernelRequest::AcquireResource {
            agent_id: "agent-a".into(),
            resource: KernelResource::Window {
                window_id: "win:1:1:1".into(),
            },
            lock_mode: LockMode::ExclusiveWrite,
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert!(matches!(
        gate.check_step(&KernelRequest::AcquireResource {
            agent_id: "agent-b".into(),
            resource: KernelResource::Window {
                window_id: "win:1:1:1".into(),
            },
            lock_mode: LockMode::ExclusiveWrite,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));

    // 2. Unauthorized agent rejected (agent-a is not allowed win:2).
    assert!(matches!(
        gate.check_step(&KernelRequest::AcquireResource {
            agent_id: "agent-a".into(),
            resource: KernelResource::Window {
                window_id: "win:2:2:2".into(),
            },
            lock_mode: LockMode::ExclusiveWrite,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));
    assert!(matches!(
        gate.check_step(&KernelRequest::ExecuteAction {
            agent_id: "agent-a".into(),
            window_id: "win:2:2:2".into(),
            requires_physical_input: false,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));

    // 3. Acyclic wait graph: agent-b acquires win:2, waits for win:1 -> agent-a requesting win:2 is rejected!
    assert_eq!(
        gate.check_step(&KernelRequest::AcquireResource {
            agent_id: "agent-b".into(),
            resource: KernelResource::Window {
                window_id: "win:2:2:2".into(),
            },
            lock_mode: LockMode::ExclusiveWrite,
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert_eq!(
        gate.check_step(&KernelRequest::RegisterWait {
            agent_id: "agent-b".into(),
            resource: KernelResource::Window {
                window_id: "win:1:1:1".into(),
            },
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert!(matches!(
        gate.check_step(&KernelRequest::RegisterWait {
            agent_id: "agent-a".into(),
            resource: KernelResource::Window {
                window_id: "win:2:2:2".into(),
            },
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));

    // 4. Stopped / paused agent rejected.
    assert_eq!(
        gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: "agent-a".into(),
            to_status: KernelAgentStatus::PausedByHuman,
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert!(matches!(
        gate.check_step(&KernelRequest::ExecuteAction {
            agent_id: "agent-a".into(),
            window_id: "win:1:1:1".into(),
            requires_physical_input: false,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));
    // Resume back to Idle.
    assert_eq!(
        gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: "agent-a".into(),
            to_status: KernelAgentStatus::Idle,
        })
        .unwrap(),
        KernelDecision::Accept
    );

    // 5. Released resource rejected.
    assert_eq!(
        gate.check_step(&KernelRequest::ReleaseResource {
            agent_id: "agent-a".into(),
            resource: KernelResource::Window {
                window_id: "win:1:1:1".into(),
            },
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert!(matches!(
        gate.check_step(&KernelRequest::ExecuteAction {
            agent_id: "agent-a".into(),
            window_id: "win:1:1:1".into(),
            requires_physical_input: false,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));

    // 6. STRICT_ISOLATED forbids PhysicalInput / ForegroundFocus / Clipboard.
    for forbidden in [
        KernelResource::PhysicalInput,
        KernelResource::ForegroundFocus,
        KernelResource::Clipboard,
    ] {
        assert!(matches!(
            gate.check_step(&KernelRequest::AcquireResource {
                agent_id: "agent-b".into(),
                resource: forbidden,
                lock_mode: LockMode::ExclusiveWrite,
            })
            .unwrap(),
            KernelDecision::Reject { .. }
        ));
    }

    // 7. Invalid agent transition rejected (Stopped -> Working is forbidden) + valid atomic HandoffWindow.
    assert_eq!(
        gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: "agent-a".into(),
            to_status: KernelAgentStatus::Stopped,
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert!(matches!(
        gate.check_step(&KernelRequest::TransitionAgent {
            agent_id: "agent-a".into(),
            to_status: KernelAgentStatus::Working,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));

    // Register active agent-c and test atomic handoff from agent-b -> agent-c on win:2.
    assert_eq!(
        gate.check_step(&KernelRequest::RegisterAgent {
            agent_id: "agent-c".into(),
            allow_all_windows: true,
            allowed_windows: vec![],
        })
        .unwrap(),
        KernelDecision::Accept
    );
    assert_eq!(
        gate.check_step(&KernelRequest::HandoffWindow {
            from_agent_id: "agent-b".into(),
            to_agent_id: "agent-c".into(),
            window_id: "win:2:2:2".into(),
        })
        .unwrap(),
        KernelDecision::Accept
    );
    // agent-b immediately rejected; agent-c immediately accepted!
    assert!(matches!(
        gate.check_step(&KernelRequest::ExecuteAction {
            agent_id: "agent-b".into(),
            window_id: "win:2:2:2".into(),
            requires_physical_input: false,
        })
        .unwrap(),
        KernelDecision::Reject { .. }
    ));
    assert_eq!(
        gate.check_step(&KernelRequest::ExecuteAction {
            agent_id: "agent-c".into(),
            window_id: "win:2:2:2".into(),
            requires_physical_input: false,
        })
        .unwrap(),
        KernelDecision::Accept
    );
}

#[test]
fn phase3_character_png_badge_gm_assign_progress_and_atomic_handoff() {
    let _serial = serialize_win32_test();
    let badge_path = std::env::var("CRUNCH_SCRATCH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("phase3_test_character_badge.png");
    write_test_badge_png(&badge_path);

    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let expected_kernel = if discover_kernel_binary(None).is_some() {
        KernelMode::Lean4
    } else {
        KernelMode::RustMirror
    };
    assert_eq!(runtime.kernel_mode(), expected_kernel);

    let app = TestWin32App::spawn("crunch-mouse P3 Handoff", 160, 150, 440, 340)
        .expect("spawn test app");
    let wid = app.window_id().unwrap();

    // GM assigns window to Agent A with character PNG icon badge & task_id.
    let (cur_a, assigned_win) = runtime
        .assign_window(
            "agent-a",
            wid,
            Some("task-101".into()),
            None,
            Some(CharacterProfile {
                character_id: Some("char-sakura".into()),
                character_name: Some("Sakura".into()),
                icon_path: Some(badge_path.display().to_string()),
            }),
            CursorColor::from_hex("#FF66AA"),
            true,
        )
        .unwrap();
    assert_eq!(cur_a.character_name.as_deref(), Some("Sakura"));
    assert_eq!(cur_a.task_id.as_deref(), Some("task-101"));
    assert!(cur_a.visible);
    let expected_cx = assigned_win.client_rect.left + assigned_win.client_rect.width() / 2;
    let expected_cy = assigned_win.client_rect.top + assigned_win.client_rect.height() / 2;
    assert_eq!(cur_a.position, PointI32::new(expected_cx, expected_cy));

    // Update task progress & render on overlay without stealing focus.
    let updated = runtime
        .update_task_progress(
            "agent-a",
            Some(&cur_a.cursor_id),
            None,
            Some(70),
            Some("Typing".into()),
        )
        .unwrap();
    assert_eq!(updated.task_progress, Some(70));

    runtime
        .execute_action(
            "agent-a",
            &cur_a.cursor_id,
            wid,
            InputAction::MouseDown {
                x: 110,
                y: 210,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(50));
    assert_ne!(get_foreground_hwnd(), app.hwnd());

    // Atomic handoff from Agent A -> Agent B (must release A's held button cleanly!).
    let handoff = runtime
        .handoff_window(
            "agent-a",
            "agent-b",
            wid,
            Some("task-102".into()),
            Some(CharacterProfile {
                character_id: Some("char-sora".into()),
                character_name: Some("Sora".into()),
                icon_path: Some(badge_path.display().to_string()),
            }),
            CursorColor::from_hex("#40C4FF"),
            Some("Finish edit".into()),
        )
        .unwrap();
    assert_eq!(handoff.kernel_mode, expected_kernel);
    assert_eq!(handoff.released_held_inputs, 1);

    // Agent A immediately loses access.
    assert!(runtime
        .execute_action(
            "agent-a",
            &cur_a.cursor_id,
            wid,
            InputAction::Click {
                x: 100,
                y: 210,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .is_err());

    // Agent B can immediately operate the window!
    runtime
        .execute_action(
            "agent-b",
            &handoff.to_cursor_id,
            wid,
            InputAction::TypeText {
                text: "HandoffOK".into(),
                sensitive: false,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(50));
    assert!(app.edit_text().contains("HandoffOK"));

    // Verify old cursor is hidden and new cursor is visible after handoff.
    let st_after_handoff = runtime.get_state();
    let old_cur = st_after_handoff
        .cursors
        .iter()
        .find(|c| c.cursor_id == cur_a.cursor_id)
        .unwrap();
    assert!(!old_cur.visible, "old owner cursor must be hidden after handoff");
    assert_eq!(old_cur.target_window, None);
    let new_cur = st_after_handoff
        .cursors
        .iter()
        .find(|c| c.cursor_id == handoff.to_cursor_id)
        .unwrap();
    assert!(new_cur.visible, "new owner cursor must be visible after handoff");
    assert_eq!(new_cur.target_window, Some(wid));

    // Unassign window -> agent-b's cursor becomes hidden and overlay hides it too.
    runtime.unassign_window("agent-b", wid).unwrap();
    thread::sleep(Duration::from_millis(50));
    let st_after_unassign = runtime.get_state();
    let unassigned_cur = st_after_unassign
        .cursors
        .iter()
        .find(|c| c.cursor_id == handoff.to_cursor_id)
        .unwrap();
    assert!(!unassigned_cur.visible, "unassigned cursor must be hidden");
    assert_eq!(unassigned_cur.target_window, None);
    if let Some(ov_stats) = runtime.overlay_stats() {
        assert_eq!(
            ov_stats.visible_cursors, 0,
            "overlay must not render hidden cursors"
        );
    }

    // Verify WindowHandoff event and Lean4 kernel_mode in audit log.
    let evs = runtime.get_events(None, 100);
    assert!(evs
        .iter()
        .any(|e| matches!(e.event, EngineEvent::WindowHandoff { .. })));
    let audits = runtime.get_audit_log(None, 50);
    assert!(audits.iter().all(|a| a.kernel_mode == expected_kernel));

    let _ = std::fs::remove_file(&badge_path);
}

fn write_test_badge_png(path: &std::path::Path) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let mut data = vec![0u8; 32 * 32 * 4];
    for chunk in data.as_chunks_mut::<4>().0 {
        chunk[0] = 90;
        chunk[1] = 200;
        chunk[2] = 255;
        chunk[3] = 255;
    }
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), 32, 32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&data).unwrap();
}

/// Spawns a tiny local loopback mock CDP server supporting `/json/list` and RFC 6455 WebSocket.
fn spawn_mock_cdp_server() -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    use base64::Engine as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock CDP");
    let port = listener.local_addr().unwrap().port();
    let seen_methods = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_methods);

    // 1x1 valid PNG bytes for Page.captureScreenshot.
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&[255u8; 16]).unwrap();
    }
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);

    thread::spawn(move || {
        for stream_res in listener.incoming().take(16) {
            let Ok(mut stream) = stream_res else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") && req_buf.len() < 8192 {
                if stream.read_exact(&mut b).is_err() {
                    break;
                }
                req_buf.push(b[0]);
            }
            let req_str = String::from_utf8_lossy(&req_buf);
            let first_line = req_str.lines().next().unwrap_or("");
            if first_line.starts_with("GET /json/list") {
                let body = serde_json::json!([{
                    "id": "page-1",
                    "title": "Mock Chrome Page",
                    "type": "page",
                    "url": "http://127.0.0.1/",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/page-1")
                }])
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("GET /devtools/page/") {
                let upgrade = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: mock-accept\r\n\r\n";
                if stream.write_all(upgrade.as_bytes()).is_err() {
                    continue;
                }
                loop {
                    let mut hdr = [0u8; 2];
                    if stream.read_exact(&mut hdr).is_err() {
                        break;
                    }
                    let masked = (hdr[1] & 0x80) != 0;
                    let len_code = hdr[1] & 0x7f;
                    let len: usize = match len_code {
                        0..=125 => usize::from(len_code),
                        126 => {
                            let mut lb = [0u8; 2];
                            if stream.read_exact(&mut lb).is_err() {
                                break;
                            }
                            usize::from(u16::from_be_bytes(lb))
                        }
                        _ => {
                            let mut lb = [0u8; 8];
                            if stream.read_exact(&mut lb).is_err() {
                                break;
                            }
                            u64::from_be_bytes(lb) as usize
                        }
                    };
                    let mut mask = [0u8; 4];
                    if masked && stream.read_exact(&mut mask).is_err() {
                        break;
                    }
                    let mut payload = vec![0u8; len];
                    if stream.read_exact(&mut payload).is_err() {
                        break;
                    }
                    if masked {
                        for (i, byte) in payload.iter_mut().enumerate() {
                            *byte ^= mask[i % 4];
                        }
                    }
                    let Ok(msg): Result<serde_json::Value, _> = serde_json::from_slice(&payload)
                    else {
                        break;
                    };
                    let id = msg["id"].as_u64().unwrap_or(1);
                    let method = msg["method"].as_str().unwrap_or("").to_string();
                    seen_clone.lock().unwrap().push(method.clone());

                    let result = match method.as_str() {
                        "Page.captureScreenshot" => serde_json::json!({ "data": png_b64 }),
                        "Accessibility.getFullAXTree" => serde_json::json!({
                            "nodes": [
                                {
                                    "nodeId": "1",
                                    "role": { "value": "RootWebArea" },
                                    "name": { "value": "Mock Page" },
                                    "childIds": ["2"]
                                },
                                {
                                    "nodeId": "2",
                                    "role": { "value": "button" },
                                    "name": { "value": "Submit" },
                                    "childIds": []
                                }
                            ]
                        }),
                        "Runtime.evaluate" => serde_json::json!({
                            "result": { "value": { "ok": true } }
                        }),
                        _ => serde_json::json!({}),
                    };
                    let reply = serde_json::json!({ "id": id, "result": result }).to_string();
                    let rb = reply.as_bytes();
                    let mut frame = Vec::with_capacity(rb.len() + 10);
                    frame.push(0x81);
                    if rb.len() < 126 {
                        frame.push(rb.len() as u8);
                    } else {
                        frame.push(126);
                        frame.extend_from_slice(&(rb.len() as u16).to_be_bytes());
                    }
                    frame.extend_from_slice(rb);
                    if stream.write_all(&frame).is_err() {
                        break;
                    }
                }
            }
        }
    });

    (port, seen_methods)
}

#[test]
fn phase4_cdp_backend_e2e_against_local_mock_server() {
    use crunch_mouse_core::{
        BackendKind, BackendSelector, ElementAction, ImageFormat, InputBackend, RectI32, WindowId,
        WindowInfo,
    };
    use crunch_mouse_win32::{CdpBackend, CdpEndpointConfig};

    let (port, seen) = spawn_mock_cdp_server();
    let cdp = CdpBackend::new();

    // Non-loopback host MUST be rejected per FR-028!
    let bad = cdp.register_endpoint(CdpEndpointConfig {
        endpoint_id: "remote".into(),
        host: "192.168.1.50".into(),
        port,
        matched_apps: vec!["chrome.exe".into()],
        title_filter: None,
    });
    assert!(matches!(bad, Err(CoreError::PermissionDenied { .. })));

    // Register loopback endpoint for chrome.exe.
    cdp.register_endpoint(CdpEndpointConfig {
        endpoint_id: "local-chrome".into(),
        host: "127.0.0.1".into(),
        port,
        matched_apps: vec!["chrome.exe".into()],
        title_filter: Some("Mock Chrome".into()),
    })
    .unwrap();

    let chrome_win = WindowInfo {
        window_id: WindowId::new(0x1234, 42, 99),
        canonical_id: "win:1234:42:99".into(),
        hwnd: 0x1234,
        pid: 42,
        process_start_time_100ns: 99,
        title: "Mock Chrome Page - Google Chrome".into(),
        class_name: "Chrome_WidgetWin_1".into(),
        app_name: "chrome.exe".into(),
        window_rect: RectI32::new(0, 0, 800, 600),
        client_rect: RectI32::new(0, 0, 800, 600),
        dpi: 96,
        visible: true,
        minimized: false,
        is_elevated: Some(false),
        owner_agent: None,
        available_backends: vec![BackendKind::Cdp],
    };

    // BackendSelector prefers CDP over Win32Message for chrome.exe in StrictIsolated mode!
    let backends: Vec<Box<dyn crunch_mouse_core::InputBackend>> = vec![
        Box::new(crunch_mouse_win32::Win32MessageBackend::new()),
        Box::new(cdp.clone()),
    ];

    let click_out = BackendSelector::execute_with_fallback(
        &backends,
        OperationMode::StrictIsolated,
        &chrome_win,
        &InputAction::Click {
            x: 120,
            y: 80,
            button: MouseButton::Left,
        },
    )
    .unwrap();
    assert_eq!(click_out.backend, BackendKind::Cdp);
    assert!(cdp.capabilities(&chrome_win).non_interfering);
    assert!(click_out.side_effects.dispatched_to_target);
    assert!(!click_out.side_effects.modified_clipboard);
    assert_ne!(get_foreground_hwnd(), chrome_win.hwnd);

    let type_out = BackendSelector::execute_with_fallback(
        &backends,
        OperationMode::StrictIsolated,
        &chrome_win,
        &InputAction::TypeText {
            text: "日本語CDP入力OK".into(),
            sensitive: false,
        },
    )
    .unwrap();
    assert_eq!(type_out.backend, BackendKind::Cdp);

    let inv_out = BackendSelector::execute_with_fallback(
        &backends,
        OperationMode::StrictIsolated,
        &chrome_win,
        &InputAction::InvokeElement {
            element_id: "#submit".into(),
            element_action: ElementAction::Invoke,
        },
    )
    .unwrap();
    assert_eq!(inv_out.backend, BackendKind::Cdp);

    let shot = cdp
        .capture_screenshot(&chrome_win, ImageFormat::Png, 80)
        .unwrap();
    assert!(matches!(shot.status, CaptureStatus::Captured { .. }));
    assert_eq!(shot.mime_type, "image/png");
    assert_eq!(shot.meta.unwrap().image_size.width, 2);

    let tree = cdp.get_ui_tree(&chrome_win, 4, 50).unwrap();
    assert!(tree.untrusted_external_data, "CDP AX/DOM tree MUST be untrusted (FR-026)");
    assert_eq!(tree.element_count, 2);
    assert_eq!(tree.root.children[0].name, "Submit");

    let recorded = seen.lock().unwrap().clone();
    assert!(recorded.contains(&"Input.dispatchMouseEvent".to_string()));
    assert!(recorded.contains(&"Input.insertText".to_string()));
    assert!(recorded.contains(&"Runtime.evaluate".to_string()));
    assert!(recorded.contains(&"Page.captureScreenshot".to_string()));
    assert!(recorded.contains(&"Accessibility.getFullAXTree".to_string()));
}

#[test]
fn phase4_jsonrpc_app_adapter_blender_ipc_mock() {
    use crunch_mouse_core::{
        AdapterRegistry, AppAdapterBackend, BackendKind, BackendSelector, RectI32, WindowId,
        WindowInfo,
    };
    use crunch_mouse_win32::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock adapter");
    let port = listener.local_addr().unwrap().port();
    let expected_token = "blender-secret-123";

    thread::spawn(move || {
        for stream_res in listener.incoming().take(4) {
            let Ok(mut stream) = stream_res else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let auth_ok = req.contains(&format!("Authorization: Bearer {expected_token}"));
            let resp = if !auth_ok {
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "ok": true, "evidence": "blender_cube_selected" }
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // Reject non-loopback host per FR-028.
    let bad = JsonRpcAppAdapter::new(JsonRpcAppAdapterConfig {
        adapter_id: "remote_blender".into(),
        name: "Remote".into(),
        host: "10.0.0.5".into(),
        port,
        path: "/rpc".into(),
        matched_apps: vec!["blender.exe".into()],
        semantic_actions: vec![],
        auth_token: None,
    });
    assert!(matches!(bad, Err(CoreError::PermissionDenied { .. })));

    let blender_win = WindowInfo {
        window_id: WindowId::new(0x5555, 77, 100),
        canonical_id: "win:5555:77:100".into(),
        hwnd: 0x5555,
        pid: 77,
        process_start_time_100ns: 100,
        title: "Blender 4.2 - Scene.blend".into(),
        class_name: "GHOST_WindowClass".into(),
        app_name: "blender.exe".into(),
        window_rect: RectI32::new(0, 0, 1280, 720),
        client_rect: RectI32::new(0, 0, 1280, 720),
        dpi: 96,
        visible: true,
        minimized: false,
        is_elevated: Some(false),
        owner_agent: None,
        available_backends: vec![BackendKind::AppAdapter],
    };

    // Wrong token -> PermissionDenied.
    let bad_auth = JsonRpcAppAdapter::blender_ipc(port, Some("wrong".into())).unwrap();
    let reg_bad = Arc::new(AdapterRegistry::new());
    reg_bad.register(Arc::new(bad_auth));
    let res_bad = BackendSelector::execute_with_fallback(
        &[Box::new(AppAdapterBackend::new(reg_bad))],
        OperationMode::StrictIsolated,
        &blender_win,
        &InputAction::Click {
            x: 320,
            y: 240,
            button: MouseButton::Left,
        },
    );
    assert!(matches!(res_bad, Err(CoreError::PermissionDenied { .. })));

    // Valid token -> succeeds via AppAdapter with zero interference!
    let good = JsonRpcAppAdapter::blender_ipc(port, Some(expected_token.into())).unwrap();
    let reg_good = Arc::new(AdapterRegistry::new());
    reg_good.register(Arc::new(good));
    let out = BackendSelector::execute_with_fallback(
        &[
            Box::new(crunch_mouse_win32::Win32MessageBackend::new()),
            Box::new(AppAdapterBackend::new(reg_good)),
        ],
        OperationMode::StrictIsolated,
        &blender_win,
        &InputAction::Click {
            x: 320,
            y: 240,
            button: MouseButton::Left,
        },
    )
    .unwrap();
    assert_eq!(out.backend, BackendKind::AppAdapter);
    assert_eq!(
        out.verification,
        VerificationStatus::Verified {
            evidence: "blender_cube_selected".into()
        }
    );
    assert!(out.side_effects.dispatched_to_target);
    assert!(!out.side_effects.modified_clipboard);
    assert_ne!(get_foreground_hwnd(), blender_win.hwnd);
}

#[test]
fn phase4_vlm_jpeg_crop_diff_overlay_and_replay_visual_and_execute() {
    let _serial = serialize_win32_test();
    use crunch_mouse_core::{CoordinateSpace, ImageFormat, PointF64, RectI32, ReplayMode, ReplayStepStatus};

    let scratch_log = std::env::var("CRUNCH_SCRATCH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("phase4_replay_test.jsonl");
    let _ = std::fs::remove_file(&scratch_log);

    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        audit_log_path: Some(scratch_log.clone()),
        ..Default::default()
    });

    let mut app =
        TestWin32App::spawn("crunch-mouse Phase 4 VLM & Replay", 140, 140, 440, 360).expect("spawn");
    let win = app.window_info().unwrap();
    let wid = win.window_id;
    let cur = runtime.create_cursor("p4-agent", None, None, None).unwrap();
    runtime
        .acquire_window("p4-agent", wid, Some(&cur.cursor_id))
        .unwrap();

    // 1. VLM capture optimization: PNG vs JPEG+downscale + exact crop_rect coordinate roundtrip!
    let cap_png = runtime
        .screenshot(
            "p4-agent",
            Some(&cur.cursor_id),
            Some(wid),
            CaptureTarget::Client,
            CaptureOptions {
                format: ImageFormat::Png,
                ..Default::default()
            },
        )
        .unwrap();
    let cap_jpg = runtime
        .screenshot(
            "p4-agent",
            Some(&cur.cursor_id),
            Some(wid),
            CaptureTarget::Client,
            CaptureOptions {
                max_width: Some(220),
                format: ImageFormat::Jpeg,
                quality: 75,
                crop_rect: Some(RectI32::new(10, 10, 310, 210)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cap_jpg.mime_type, "image/jpeg");
    assert_eq!(&cap_jpg.png_bytes[0..2], &[0xFF, 0xD8], "valid JPEG SOI header");
    assert!(
        cap_jpg.png_bytes.len() < cap_png.png_bytes.len(),
        "VLM JPEG+downscale ({}) must be smaller than full PNG ({})",
        cap_jpg.png_bytes.len(),
        cap_png.png_bytes.len()
    );
    let jpg_meta = cap_jpg.meta.unwrap();
    assert_eq!(jpg_meta.image_size.width, 220);
    // Center of the cropped/downscaled JPEG image MUST map back to center of crop_rect (160, 110)!
    let (client_pt, _) = runtime
        .resolve_point(
            &win,
            PointF64::new(
                f64::from(jpg_meta.image_size.width) / 2.0,
                f64::from(jpg_meta.image_size.height) / 2.0,
            ),
            CoordinateSpace::CaptureImage,
            Some(&jpg_meta.snapshot_id),
        )
        .unwrap();
    assert!((client_pt.x - 160).abs() <= 2, "got client_pt.x={}", client_pt.x);
    assert!((client_pt.y - 110).abs() <= 2, "got client_pt.y={}", client_pt.y);

    // 2. Real action + sensitive redacted action + diff overlay verification.
    let _ = runtime
        .screenshot(
            "p4-agent",
            Some(&cur.cursor_id),
            Some(wid),
            CaptureTarget::Client,
            CaptureOptions::default(),
        )
        .unwrap();

    let click_out = runtime
        .execute_action(
            "p4-agent",
            &cur.cursor_id,
            wid,
            InputAction::Click {
                x: 120,
                y: 220,
                button: MouseButton::Left,
            },
            None,
            true,
        )
        .unwrap();
    assert!(click_out.dispatched);

    let type_out = runtime
        .execute_action(
            "p4-agent",
            &cur.cursor_id,
            wid,
            InputAction::TypeText {
                text: "ReplayVisibleText".into(),
                sensitive: false,
            },
            None,
            true,
        )
        .unwrap();
    assert!(matches!(
        type_out.verification,
        VerificationStatus::Verified { .. }
    ));

    runtime
        .execute_action(
            "p4-agent",
            &cur.cursor_id,
            wid,
            InputAction::TypeText {
                text: "TopSecretNeverReplay".into(),
                sensitive: true,
            },
            None,
            false,
        )
        .unwrap();

    let cap_diff = runtime
        .screenshot(
            "p4-agent",
            Some(&cur.cursor_id),
            Some(wid),
            CaptureTarget::Client,
            CaptureOptions {
                include_diff_overlay: true,
                ..Default::default()
            },
        )
        .unwrap();
    let diff = cap_diff.diff.expect("diff against previous Client frame");
    assert!(diff.meaningful_change, "visual change expected after typing");
    assert!(!diff.changed_regions.is_empty());

    // Verify JSONL never contains secret plaintext.
    let raw_log = std::fs::read_to_string(&scratch_log).unwrap();
    assert!(raw_log.contains("[REDACTED]"));
    assert!(!raw_log.contains("TopSecretNeverReplay"));

    // 3. Visual Replay: ZERO additional OS clicks dispatched!
    let clicks_before_visual = app.snapshot().left_clicks;
    let vis_summary = runtime
        .replay_audit_log(&scratch_log, ReplayMode::Visual, 10.0)
        .unwrap();
    assert_eq!(vis_summary.mode, ReplayMode::Visual);
    assert_eq!(vis_summary.total_entries, 3);
    assert_eq!(vis_summary.replayed, 2);
    assert_eq!(vis_summary.skipped_redacted, 1);
    assert_eq!(
        app.snapshot().left_clicks,
        clicks_before_visual,
        "visual replay MUST dispatch zero OS inputs"
    );

    // 4. Execute Replay: re-executes non-redacted steps, SKIPS [REDACTED] secret!
    let exec_summary = runtime
        .replay_audit_log(&scratch_log, ReplayMode::Execute, 10.0)
        .unwrap();
    assert_eq!(exec_summary.mode, ReplayMode::Execute);
    assert_eq!(exec_summary.replayed, 2);
    assert_eq!(exec_summary.skipped_redacted, 1);
    assert_eq!(exec_summary.rejected, 0);
    assert!(
        app.snapshot().left_clicks > clicks_before_visual,
        "execute replay should dispatch recorded click"
    );
    // Secret string must have occurred only once (from original run, NEVER replayed)!
    assert_eq!(
        app.edit_text().matches("TopSecretNeverReplay").count(),
        1,
        "redacted secret MUST NEVER be re-executed during replay"
    );

    // 5. Close target window -> Execute Replay MUST reject stale WindowId!
    app.close_now();
    let stale_summary = runtime
        .replay_audit_log(&scratch_log, ReplayMode::Execute, 10.0)
        .unwrap();
    assert!(stale_summary.rejected >= 2);
    assert!(stale_summary
        .steps
        .iter()
        .any(|s| s.status == ReplayStepStatus::RejectedStale));

    let _ = std::fs::remove_file(&scratch_log);
}

#[test]
fn human_auto_resume_syncs_lean4_kernel_back_to_active_and_ignores_other_window() {
    let _serial = serialize_win32_test();
    // Enable LIVE HumanPriorityMonitor + LIVE Lean 4 kernel with fast 150ms auto-resume!
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: true,
        default_resume_policy: ResumePolicy::AutoAfterIdleMs { idle_ms: 150 },
        ..Default::default()
    });
    let expected_kernel = if discover_kernel_binary(None).is_some() {
        KernelMode::Lean4
    } else {
        KernelMode::RustMirror
    };
    assert_eq!(runtime.kernel_mode(), expected_kernel);

    let app = TestWin32App::spawn("crunch-mouse Othello AutoResume", 150, 150, 420, 320)
        .expect("spawn target");
    let win = app.window_info().unwrap();
    let wid = win.window_id;
    let (cur, _) = runtime
        .assign_window("othello-ai", wid, Some("game-1".into()), None, None, None, true)
        .unwrap();

    // 1. Human input on an UNRELATED window (even at overlapping screen coordinates) MUST NOT pause!
    let other_hwnd = 0xBEEF_0001u64;
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 1000,
        foreground_hwnd: other_hwnd,
        cursor_pos: PointI32::new(win.window_rect.left + 40, win.window_rect.top + 40),
        cursor_root_hwnd: other_hwnd,
        sampled_at_ms: crunch_mouse_core::EngineState::now_ms(),
        ..Default::default()
    });
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 1050,
        foreground_hwnd: other_hwnd,
        cursor_pos: PointI32::new(win.window_rect.left + 60, win.window_rect.top + 60),
        cursor_root_hwnd: other_hwnd,
        sampled_at_ms: crunch_mouse_core::EngineState::now_ms(),
        ..Default::default()
    });
    assert!(
        runtime
            .execute_action(
                "othello-ai",
                &cur.cursor_id,
                wid,
                InputAction::Click {
                    x: 100,
                    y: 200,
                    button: MouseButton::Left,
                },
                None,
                false,
            )
            .is_ok(),
        "unrelated window human clicks must NOT pause background AI"
    );

    // 2. Human directly clicks AI's target window -> BOTH Rust & Lean 4 transition to PausedByHuman.
    let now = crunch_mouse_core::EngineState::now_ms();
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 2000,
        foreground_hwnd: win.hwnd,
        cursor_pos: PointI32::new(win.window_rect.left + 80, win.window_rect.top + 80),
        cursor_root_hwnd: win.hwnd,
        mouse_button_active: Some(true),
        sampled_at_ms: now,
        ..Default::default()
    });
    assert!(matches!(
        runtime.execute_action(
            "othello-ai",
            &cur.cursor_id,
            wid,
            InputAction::Move { x: 80, y: 120 },
            None,
            false,
        ),
        Err(CoreError::PausedByHuman { .. })
    ));

    // 3. Wait for live HumanPriorityMonitor thread (50ms poll) to auto-resume after 150ms idle!
    //    CRITICAL REGRESSION CHECK: Lean 4 kernel MUST receive TransitionAgent(Idle) and ACCEPT!
    thread::sleep(Duration::from_millis(320));
    let after_resume = runtime.execute_action(
        "othello-ai",
        &cur.cursor_id,
        wid,
        InputAction::Click {
            x: 110,
            y: 210,
            button: MouseButton::Left,
        },
        None,
        false,
    );
    assert!(
        after_resume.is_ok(),
        "Lean 4 kernel must NOT stay permanently locked in PausedByHuman after auto-resume: {after_resume:?}"
    );

    // 4. Even if Lean 4 kernel drifted to PausedByHuman while Rust is active, assign_window recovers it!
    runtime.unassign_window("othello-ai", wid).unwrap();
    let _ = runtime.kernel_gate().check_step(&KernelRequest::TransitionAgent {
        agent_id: "othello-ai".into(),
        to_status: KernelAgentStatus::PausedByHuman,
    });
    let (reassigned, _) = runtime
        .assign_window("othello-ai", wid, Some("game-2".into()), None, None, None, true)
        .unwrap();
    assert!(
        runtime
            .execute_action(
                "othello-ai",
                &reassigned.cursor_id,
                wid,
                InputAction::Move { x: 90, y: 120 },
                None,
                false,
            )
            .is_ok(),
        "assign_window must ensure Lean 4 kernel is active when Rust agent is active"
    );
}

#[test]
fn smooth_slide_and_interruptible_wait_abort_on_emergency_stop() {
    let _serial = serialize_win32_test();
    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    }));
    let app =
        TestWin32App::spawn("crunch-mouse Slide Test", 160, 160, 420, 320).expect("spawn target");
    let win = app.window_info().unwrap();
    let wid = win.window_id;
    let (cur, _) = runtime
        .assign_window("slide-agent", wid, None, None, None, None, true)
        .unwrap();

    // Smooth slide moves cursor smoothly to target client coordinates.
    let target_pt = PointI32::new(60, 70);
    runtime
        .smooth_slide_cursor("slide-agent", &cur.cursor_id, wid, target_pt, 50)
        .unwrap();
    let st = runtime.get_state();
    let pos = st
        .cursors
        .iter()
        .find(|c| c.cursor_id == cur.cursor_id)
        .unwrap()
        .position;
    assert_eq!(
        pos,
        PointI32::new(win.client_rect.left + 60, win.client_rect.top + 70)
    );

    // Triggering emergency_stop mid-slide aborts immediately!
    let rt_bg = Arc::clone(&runtime);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(35));
        rt_bg.emergency_stop("slide abort test");
    });
    let t0 = Instant::now();
    let slide_res = runtime.smooth_slide_cursor(
        "slide-agent",
        &cur.cursor_id,
        wid,
        PointI32::new(300, 200),
        1000,
    );
    assert!(matches!(slide_res, Err(CoreError::EmergencyStopActive { .. })));
    assert!(
        t0.elapsed() < Duration::from_millis(400),
        "slide must abort promptly on emergency stop"
    );

    // wait_interruptible also rejects immediately while emergency stop is active.
    assert!(matches!(
        runtime.wait_interruptible(Duration::from_millis(500)),
        Err(CoreError::EmergencyStopActive { .. })
    ));
}

#[test]
fn win32_edit_newlines_tabs_surrogate_emoji_and_ctrl_shortcuts() {
    let _serial = serialize_win32_test();
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        ..Default::default()
    });
    let app = TestWin32App::spawn("crunch-mouse Edit Newline & Ctrl Test", 170, 170, 440, 340)
        .expect("spawn target");
    let wid = app.window_id().unwrap();
    let (cur, _) = runtime
        .assign_window("notepad-agent", wid, None, None, None, None, true)
        .unwrap();

    // 1. type_text with \n, \r\n (must produce 1 newline each), Japanese, surrogate-pair emoji, and \t.
    runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::TypeText {
                text: "Line1\nLine2\r\n日本語🐋\tTab".into(),
                sensitive: false,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(60));
    let txt = app.edit_text();
    let lines: Vec<&str> = txt.split("\r\n").collect();
    assert_eq!(
        lines,
        vec!["Line1", "Line2", "日本語🐋\tTab"],
        "\\n and \\r\\n must each create exactly one line while preserving Japanese, emoji, and \\t; got {txt:?}"
    );
    assert_ne!(get_foreground_hwnd(), app.hwnd());

    // 2. Ctrl+A must select all text via EM_SETSEL without typing literal 'a'.
    let expected_utf16_len = txt.encode_utf16().count() as u32;
    let sel_before = app.edit_selection();
    assert_ne!(sel_before, (0, expected_utf16_len));

    let ctrl_a_out = runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::PressKey {
                key: "a".into(),
                modifiers: vec!["ctrl".into()],
            },
            None,
            false,
        )
        .unwrap();
    assert!(ctrl_a_out.dispatched);
    assert!(matches!(
        ctrl_a_out.verification,
        VerificationStatus::Verified { .. }
    ));
    assert_eq!(
        app.edit_selection(),
        (0, expected_utf16_len),
        "Ctrl+A must select entire Edit text"
    );
    assert_eq!(
        app.edit_text(),
        txt,
        "Ctrl+A must NOT type literal 'a' into Edit control"
    );

    // 3. Ctrl+Z must undo the latest Edit change via WM_UNDO without typing literal 'z'.
    //    First collapse selection to end, append a fresh batch via TypeText, then undo it.
    runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::PressKey {
                key: "Right".into(),
                modifiers: vec![],
            },
            None,
            false,
        )
        .unwrap();
    runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::TypeText {
                text: "UNDO_ME".into(),
                sensitive: false,
            },
            None,
            false,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(50));
    let before_undo = app.edit_text();
    assert!(before_undo.ends_with("UNDO_ME"), "got {before_undo:?}");

    let ctrl_z_out = runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::PressKey {
                key: "z".into(),
                modifiers: vec!["ctrl".into()],
            },
            None,
            false,
        )
        .unwrap();
    assert!(ctrl_z_out.dispatched);
    thread::sleep(Duration::from_millis(40));
    let after_undo = app.edit_text();
    assert_ne!(after_undo, before_undo, "Ctrl+Z must revert text via WM_UNDO");
    assert!(
        !after_undo.ends_with('z') && !after_undo.ends_with('Z'),
        "Ctrl+Z must NOT type literal 'z'; got {after_undo:?}"
    );

    // 4. Ctrl+C / Ctrl+V / Ctrl+X must be denied (clipboard banned in STRICT_ISOLATED) and NEVER type c/v/x.
    let snapshot_text = app.edit_text();
    for key in ["c", "v", "x"] {
        let res = runtime.execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::PressKey {
                key: key.into(),
                modifiers: vec!["ctrl".into()],
            },
            None,
            false,
        );
        assert!(
            matches!(res, Err(CoreError::PermissionDenied { .. })),
            "Ctrl+{key} must be rejected with PermissionDenied, got {res:?}"
        );
    }
    assert_eq!(app.edit_text(), snapshot_text);

    // 5. Unsupported Ctrl+S must be suppressed honestly without typing literal 's'.
    let ctrl_s_out = runtime
        .execute_action(
            "notepad-agent",
            &cur.cursor_id,
            wid,
            InputAction::PressKey {
                key: "s".into(),
                modifiers: vec!["ctrl".into()],
            },
            None,
            true,
        )
        .unwrap();
    assert!(!ctrl_s_out.dispatched);
    assert!(matches!(
        ctrl_s_out.verification,
        VerificationStatus::Unverified { ref reason } if reason.contains("Ctrl+S")
    ));
    assert_eq!(
        app.edit_text(),
        snapshot_text,
        "unsupported Ctrl+S must NOT type literal 's'"
    );
}

#[test]
fn win32_uia_is_password_masks_password_edit_pixels_in_screenshots() {
    use std::ffi::c_void;
    use std::sync::mpsc;

    use crunch_mouse_core::RectI32;
    use crunch_mouse_runtime::image_ops::decode_png_to_rgba;
    use crunch_mouse_runtime::{SecureFieldScan, SECURE_SCAN_BUDGET};
    use crunch_mouse_win32::{
        hwnd_to_u64, u64_to_hwnd, window_info_from_hwnd, UiAutomationBackend,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, PAINTSTRUCT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowRect, PostMessageW, PostQuitMessage, RegisterClassExW, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, MSG, SW_SHOWNOACTIVATE, WINDOW_STYLE, WM_CLOSE,
        WM_DESTROY, WM_PAINT, WNDCLASSEXW, WS_BORDER, WS_CHILD, WS_EX_NOACTIVATE,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const ES_PASSWORD_BIT: u32 = 0x0020;

    unsafe extern "system" fn pwd_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00E0_B060));
                let _ = FillRect(hdc, &ps.rcPaint, brush);
                let _ = DeleteObject(brush);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    let _serial = serialize_win32_test();
    let (tx, rx) = mpsc::channel::<(u64, u64)>();
    let handle = thread::Builder::new()
        .name("crunch-mouse-pwd-test".into())
        .spawn(move || {
            crunch_mouse_win32::init_dpi_awareness();
            let class_name: Vec<u16> = "CrunchMousePasswordTestClass\0".encode_utf16().collect();
            let hinst = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(pwd_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            unsafe {
                let _ = RegisterClassExW(&wc);
            }
            let title: Vec<u16> = "CrunchMouse Password Redaction Test\0"
                .encode_utf16()
                .collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_OVERLAPPEDWINDOW,
                    160,
                    160,
                    420,
                    260,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                )
            }
            .expect("create password test window");
            let edit_class: Vec<u16> = "EDIT\0".encode_utf16().collect();
            let secret_init: Vec<u16> = "SuperSecret123\0".encode_utf16().collect();
            let edit_hwnd = unsafe {
                CreateWindowExW(
                    Default::default(),
                    PCWSTR(edit_class.as_ptr()),
                    PCWSTR(secret_init.as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_PASSWORD_BIT),
                    40,
                    50,
                    240,
                    36,
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::HMENU(2001 as *mut c_void),
                    hinst,
                    None,
                )
            }
            .expect("create ES_PASSWORD edit control");
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = tx.send((hwnd_to_u64(hwnd), hwnd_to_u64(edit_hwnd)));
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })
        .expect("spawn password test window thread");

    let (hwnd_raw, edit_raw) = rx.recv_timeout(Duration::from_secs(3)).expect("window ready");
    thread::sleep(Duration::from_millis(120));

    let win = window_info_from_hwnd(u64_to_hwnd(hwnd_raw), &|_| None).expect("window_info");
    let mut edit_rect_win = RECT::default();
    unsafe { GetWindowRect(u64_to_hwnd(edit_raw), &mut edit_rect_win) }.expect("edit rect");
    let edit_rect = RectI32::new(
        edit_rect_win.left,
        edit_rect_win.top,
        edit_rect_win.right,
        edit_rect_win.bottom,
    );

    // 1. Direct UIA IsPassword scan detects the ES_PASSWORD control.
    let scan = UiAutomationBackend::secure_field_regions(&win, SECURE_SCAN_BUDGET);
    let regions = match scan {
        SecureFieldScan::Complete { source, regions } => {
            assert_eq!(source, "uia_is_password");
            regions
        }
        other => panic!("expected Complete UIA password scan, got {other:?}"),
    };
    assert_eq!(regions.len(), 1, "expected 1 ES_PASSWORD field: {regions:?}");
    assert_eq!(regions[0], edit_rect);

    // 2. Full client screenshot and cropped+resized+gridded screenshot both black out the field.
    let runtime = Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: false,
        enable_hotkey: false,
        enable_human_monitor: false,
        disable_lean_kernel: true,
        ..Default::default()
    });
    let cur = runtime
        .create_cursor("pwd-agent", None, None, None)
        .unwrap();
    runtime
        .acquire_window("pwd-agent", win.window_id, Some(&cur.cursor_id))
        .unwrap();

    for opts in [
        CaptureOptions {
            force_print_window: true,
            ..Default::default()
        },
        CaptureOptions {
            crop_rect: Some(RectI32::new(20, 20, 320, 140)),
            max_width: Some(200),
            grid: true,
            grid_step: 100,
            force_print_window: true,
            ..Default::default()
        },
    ] {
        let shot = runtime
            .screenshot(
                "pwd-agent",
                Some(&cur.cursor_id),
                Some(win.window_id),
                CaptureTarget::Client,
                opts.clone(),
            )
            .expect("screenshot with password redaction");
        assert!(matches!(shot.status, CaptureStatus::Captured { .. }));
        let report = shot.redaction.as_ref().expect("redaction report");
        assert_eq!(report.source, "uia_is_password");
        assert_eq!(report.masked_regions, 1);

        let meta = shot.meta.as_ref().expect("meta");
        let img = decode_png_to_rgba(&shot.png_bytes).expect("decode PNG");
        let cap = meta.capture_rect;
        let to_px = |x: i32, y: i32| -> (u32, u32) {
            (
                ((x - cap.left) * img.width as i32 / cap.width()) as u32,
                ((y - cap.top) * img.height as i32 / cap.height()) as u32,
            )
        };
        let is_black = |x: u32, y: u32| -> bool {
            let idx = ((y * img.width + x) * 4) as usize;
            img.data[idx..idx + 3] == [0, 0, 0]
        };

        // Center of the password control must be solid black.
        let (cx, cy) = to_px(
            (edit_rect.left + edit_rect.right) / 2,
            (edit_rect.top + edit_rect.bottom) / 2,
        );
        assert!(
            is_black(cx, cy),
            "password control center ({cx},{cy}) must be solid black"
        );

        // Background below the password control must stay non-black.
        let (bx, by) = to_px(
            (edit_rect.left + edit_rect.right) / 2,
            edit_rect.bottom + 24,
        );
        assert!(
            !is_black(bx, by),
            "background outside password field ({bx},{by}) must stay visible"
        );
    }

    unsafe {
        let _ = PostMessageW(u64_to_hwnd(hwnd_raw), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let _ = handle.join();
}
