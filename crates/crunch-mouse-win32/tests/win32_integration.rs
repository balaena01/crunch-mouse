use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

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
    assert!(matches!(c1.status, CaptureStatus::Captured { .. }));
    assert!(runtime.wgc_pool_active_sessions() >= 1);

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
    assert!(warm_ms < cold_ms + 50.0, "warm capture ({warm_ms}ms) should be fast vs cold ({cold_ms}ms)");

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
    assert!(matches!(
        runtime.inherit_dialog("p2-agent", wid, dlg_wid, None),
        Err(CoreError::DialogInheritanceDenied { .. })
    ));

    runtime.set_dialog_policy(DialogInheritancePolicy {
        enabled: true,
        allow_owned_dialogs: true,
        allow_popup_menus: true,
    });
    let inherited = runtime
        .inherit_dialog("p2-agent", wid, dlg_wid, None)
        .unwrap();
    assert_eq!(inherited.owner_agent.as_deref(), Some("p2-agent"));
    drop(dlg);

    // 4. Deterministic human preemption -> PausedByHuman -> AutoAfterIdleMs resume (FR-018).
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 100,
        foreground_hwnd: 0,
        cursor_pos: PointI32::new(0, 0),
        sampled_at_ms: 1000,
    });
    runtime.inject_human_sample(HumanActivitySample {
        last_input_tick_ms: 200,
        foreground_hwnd: win.hwnd,
        cursor_pos: PointI32::new(win.window_rect.left + 50, win.window_rect.top + 50),
        sampled_at_ms: 1100,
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
        sampled_at_ms: 1700,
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
    let bin = discover_kernel_binary(None)
        .expect("compiled Lean 4 kernel binary kernel/.lake/build/bin/crunch-mouse-kernel.exe must exist");
    let gate = LeanKernelGate::spawn(bin, OperationMode::StrictIsolated).expect("spawn Lean 4 kernel");
    assert_eq!(gate.mode(), KernelMode::Lean4);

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
    assert_eq!(runtime.kernel_mode(), KernelMode::Lean4);

    let app = TestWin32App::spawn("crunch-mouse P3 Handoff", 160, 150, 440, 340)
        .expect("spawn test app");
    let wid = app.window_id().unwrap();

    // GM assigns window to Agent A with character PNG icon badge & task_id.
    let (cur_a, _) = runtime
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
                character_id: Some("char-kujira".into()),
                character_name: Some("Kujira".into()),
                icon_path: Some(badge_path.display().to_string()),
            }),
            CursorColor::from_hex("#40C4FF"),
            Some("Finish edit".into()),
        )
        .unwrap();
    assert_eq!(handoff.kernel_mode, KernelMode::Lean4);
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

    // Verify WindowHandoff event and Lean4 kernel_mode in audit log.
    let evs = runtime.get_events(None, 100);
    assert!(evs
        .iter()
        .any(|e| matches!(e.event, EngineEvent::WindowHandoff { .. })));
    let audits = runtime.get_audit_log(None, 50);
    assert!(audits.iter().all(|a| a.kernel_mode == KernelMode::Lean4));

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
