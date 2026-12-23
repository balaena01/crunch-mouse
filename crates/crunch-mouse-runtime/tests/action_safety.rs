//! In-memory fixtures. No platform initialization, sockets, screen access or input.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crunch_mouse_core::*;
use crunch_mouse_runtime::*;

#[derive(Default)]
struct Script {
    sends: AtomicUsize,
    releases: AtomicUsize,
    reads: AtomicUsize,
    renamed: AtomicBool,
    focus_changed: bool,
    back_in_background: AtomicBool,
    steps: Mutex<Vec<(u64, &'static str)>>,
    native_chrome: bool,
    region: Option<RectI32>,
    pixels: AtomicUsize,
    stream_stops: Mutex<Vec<Option<String>>>,
    dialog_observations: Option<(WindowInfo, WindowInfo)>,
    allow_one_shot: bool,
    barriers: Option<(mpsc::SyncSender<()>, Mutex<mpsc::Receiver<()>>)>,
}

fn window() -> WindowInfo {
    let id = WindowId::from_native(101, 22, 333);
    WindowInfo {
        window_id: id,
        canonical_id: id.canonical(),
        hwnd: id.native_id(),
        pid: id.pid,
        process_start_time_100ns: id.process_start_time_100ns,
        app_name: "fixture".into(),
        title: "Editor".into(),
        class_name: "Mock".into(),
        client_rect: RectI32::new(0, 0, 100, 100),
        window_rect: RectI32::new(0, 0, 100, 100),
        dpi: 96,
        visible: true,
        minimized: false,
        owner_agent: None,
        available_backends: vec![BackendKind::AppAdapter],
        is_elevated: Some(false),
    }
}

fn dialog() -> WindowInfo {
    let id = WindowId::from_native(102, 22, 333);
    WindowInfo {
        window_id: id,
        canonical_id: id.canonical(),
        hwnd: id.native_id(),
        title: "Confirmation".into(),
        ..window()
    }
}

struct Fixture(Arc<Script>);

impl SideEffectProbe for Script {
    fn foreground_window(&self) -> Option<u64> {
        if self.back_in_background.load(Ordering::SeqCst) {
            Some(999)
        } else if self.focus_changed && self.sends.load(Ordering::SeqCst) > 0 {
            Some(window().hwnd)
        } else if self.native_chrome {
            Some(999)
        } else {
            None
        }
    }
}

struct MockNativeBackend {
    kind: BackendKind,
    script: Arc<Script>,
}

impl InputBackend for MockNativeBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let supported_ops = match self.kind {
            BackendKind::Win32Message => vec![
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
            BackendKind::UiAutomation => vec![AllowedOp::ReadUiTree, AllowedOp::InvokeElement],
            _ => vec![],
        };
        BackendCapabilities {
            kind: self.kind,
            supported_ops,
            non_interfering: true,
            supports_background_window: true,
            supports_unicode_text: self.kind == BackendKind::Win32Message,
            notes: vec![],
        }
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        let prev = self.script.sends.fetch_add(1, Ordering::SeqCst);
        self.script
            .steps
            .lock()
            .unwrap()
            .push((window.hwnd, action.name()));
        let activated = self.script.focus_changed && prev == 0;
        Ok(ExecutionOutcome {
            backend: self.kind,
            dispatched: true,
            verification: VerificationStatus::Verified {
                evidence: "native_mock_receipt".into(),
            },
            side_effects: SideEffectReport {
                changed_foreground_window: activated,
                dispatched_to_target: true,
                may_have_executed: true,
                ..Default::default()
            },
            latency_ms: 0.0,
            diff: None,
        })
    }
}

impl PlatformBackend for Fixture {
    fn side_effect_probe(&self) -> Arc<dyn SideEffectProbe> {
        self.0.clone()
    }
    fn platform_name(&self) -> &'static str {
        "fixture"
    }
    fn platform_capabilities(&self) -> PlatformCapabilities {
        StubPlatformBackend::new("fixture").platform_capabilities()
    }
    fn list_windows(
        &self,
        _: bool,
        _: &HashSet<u64>,
        _: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        vec![window()]
    }
    fn resolve_window(
        &self,
        id: WindowId,
        owner: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        let live = self
            .0
            .dialog_observations
            .as_ref()
            .map_or_else(dialog, |(_, w)| w.clone());
        let mut info = [window(), live].into_iter().find(|w| w.window_id == id)?;
        if self.0.native_chrome {
            info.app_name = "chrome.exe".into();
            info.class_name = "Chrome_WidgetWin_1".into();
            info.available_backends = vec![BackendKind::Win32Message, BackendKind::UiAutomation];
        }
        info.owner_agent = owner(id);
        Some(info)
    }
    fn native_input_backends(&self) -> Vec<Box<dyn InputBackend>> {
        if self.0.native_chrome {
            vec![
                Box::new(MockNativeBackend {
                    kind: BackendKind::Win32Message,
                    script: self.0.clone(),
                }),
                Box::new(MockNativeBackend {
                    kind: BackendKind::UiAutomation,
                    script: self.0.clone(),
                }),
            ]
        } else {
            Vec::new()
        }
    }
    fn discover_owned_dialogs(
        &self,
        parent: &WindowInfo,
        _: DialogInheritancePolicy,
    ) -> Vec<DialogInfo> {
        let w = self
            .0
            .dialog_observations
            .as_ref()
            .map_or_else(dialog, |(w, _)| w.clone());
        vec![DialogInfo {
            window_id: w.window_id,
            canonical_id: w.canonical_id,
            owner_window_id: Some(parent.window_id),
            pid: w.pid,
            app_name: w.app_name,
            title: w.title,
            class_name: w.class_name,
            kind: DialogKind::ConfirmDialog,
            is_elevated: w.is_elevated,
            is_system_dialog: false,
            eligible_for_inheritance: true,
            denial_reason: None,
        }]
    }
    fn capture(
        &self,
        _: Option<&WindowInfo>,
        _: &CaptureTarget,
        _: &CaptureOptions,
    ) -> CaptureResult {
        assert!(self.0.allow_one_shot, "Unexpected screenshot");
        CaptureResult::failed(CaptureStatus::Unavailable {
            reason: "one-shot".into(),
        })
    }
    fn capture_acquired_window(
        &self,
        win: &WindowInfo,
        _: &CaptureTarget,
        options: &CaptureOptions,
        request: &FrameRequest,
        lease: &dyn Fn() -> bool,
    ) -> CaptureResult {
        assert!(lease());
        if self.0.focus_changed {
            return FrameCache::default().render(
                request,
                RgbaImage {
                    width: 100,
                    height: 100,
                    data: vec![self.0.sends.load(Ordering::SeqCst) as u8; 40_000],
                },
                "fixture".into(),
                win.window_id,
                win.window_rect,
                win.client_rect,
                win.client_rect,
                win.dpi,
                options,
            );
        }
        let (started, resume) = self.0.barriers.as_ref().unwrap();
        started.send(()).unwrap();
        resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(!lease(), "an old lease must never revive");
        // Simulate a late native callback even after cancellation.
        FrameCache::default().render(
            request,
            RgbaImage {
                width: 1,
                height: 1,
                data: vec![0; 4],
            },
            "fixture".into(),
            win.window_id,
            win.window_rect,
            win.client_rect,
            win.window_rect,
            win.dpi,
            options,
        )
    }
    fn stop_capture_streams(&self, agent: Option<&str>) {
        self.0
            .stream_stops
            .lock()
            .unwrap()
            .push(agent.map(str::to_owned));
    }
    fn capture_raw_rgba(
        &self,
        _: &WindowInfo,
        rect: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        assert_eq!(rect, self.0.region);
        let r = rect.expect("No whole-window capture");
        self.0.pixels.fetch_add(1, Ordering::SeqCst);
        let level = if self.0.sends.load(Ordering::SeqCst) > 0 {
            255
        } else {
            0
        };
        Some((
            r.width() as u32,
            r.height() as u32,
            vec![level; (r.width() * r.height() * 4) as usize],
        ))
    }
    fn get_ui_tree(
        &self,
        win: &WindowInfo,
        _: usize,
        _: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        self.0.reads.fetch_add(1, Ordering::SeqCst);
        Ok(UiTreeSnapshot {
            window_id: win.window_id,
            captured_at_ms: 0,
            element_count: 1,
            untrusted_external_data: true,
            complete: true,
            root: UiElementNode {
                element_id: "adapter:submit".into(),
                automation_id: "submit".into(),
                name: if self.0.renamed.load(Ordering::SeqCst) {
                    "Cancel"
                } else {
                    "Submit"
                }
                .into(),
                control_type: "Button".into(),
                class_name: "Mock".into(),
                bounding_rect: win.client_rect,
                enabled: true,
                offscreen: false,
                value: Some("saved".into()),
                toggle_state: Some("on".into()),
                supported_patterns: vec![],
                parent_id: None,
                children: vec![],
                protection: crunch_mouse_core::FieldProtection::Public,
            },
        })
    }
}

impl AppAdapter for Script {
    fn info(&self) -> AdapterInfo {
        AdapterInfo {
            adapter_id: "script".into(),
            name: "script".into(),
            matched_apps: vec!["fixture".into(), "chrome.exe".into()],
            endpoint: None,
            non_interfering: true,
            semantic_actions: vec![],
            supported_ops: vec![
                AllowedOp::InvokeElement,
                AllowedOp::Click,
                AllowedOp::PressKey,
                AllowedOp::MouseDownUp,
            ],
        }
    }
    fn execute(&self, _: &WindowInfo, _: &InputAction) -> Result<ExecutionOutcome, CoreError> {
        unreachable!("The guarded path is required")
    }
    fn execute_checked(
        &self,
        win: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        if matches!(
            action,
            InputAction::MouseUp { .. } | InputAction::KeyUp { .. }
        ) {
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.steps.lock().unwrap().push((win.hwnd, action.name()));
        if let Some((started, proceed)) = &self.barriers {
            started.send(()).unwrap();
            proceed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            check()?;
            self.sends.fetch_add(1, Ordering::SeqCst);
        }
        Ok(ExecutionOutcome {
            backend: BackendKind::AppAdapter,
            dispatched: true,
            verification: VerificationStatus::Verified {
                evidence: "receipt".into(),
            },
            side_effects: SideEffectReport {
                changed_foreground_window: self.focus_changed
                    && !self.back_in_background.load(Ordering::SeqCst),
                dispatched_to_target: true,
                may_have_executed: true,
                ..Default::default()
            },
            latency_ms: 0.0,
            diff: None,
        })
    }
}

fn setup(script: Arc<Script>) -> (MouseRuntime<Fixture>, String) {
    let runtime = MouseRuntime::with_backend(
        Fixture(script.clone()),
        RuntimeConfig {
            enable_overlay: false,
            enable_hotkey: false,
            enable_human_monitor: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );
    runtime.register_adapter(script);
    let cursor = runtime.create_cursor("agent", None, None, None).unwrap();
    runtime
        .acquire_window("agent", window().window_id, Some(&cursor.cursor_id))
        .unwrap();
    (runtime, cursor.cursor_id)
}

fn invoke(
    rt: &MouseRuntime<Fixture>,
    cid: &str,
    opts: &ActionOptions,
) -> Result<ExecutionOutcome, CoreError> {
    rt.execute_action_with_options(
        "agent",
        cid,
        window().window_id,
        InputAction::InvokeElement {
            element_id: "adapter:submit".into(),
            element_action: ElementAction::Invoke,
        },
        None,
        false,
        None,
        opts,
    )
}

#[test]
fn expectation_overrides_receipt_and_never_retries() {
    let script = Arc::new(Script::default());
    let (rt, cid) = setup(script.clone());
    for (value, expected) in [("unsaved", false), ("saved", true)] {
        let result = invoke(
            &rt,
            &cid,
            &ActionOptions {
                expect: Some(ActionExpectation::ElementValue {
                    element_id: "adapter:submit".into(),
                    value: value.into(),
                }),
                timeout_ms: Some(0),
                tree_id: None,
            },
        )
        .unwrap();
        assert_eq!(
            matches!(result.verification, VerificationStatus::Verified { .. }),
            expected
        );
    }
    assert_eq!(script.sends.load(Ordering::SeqCst), 2);
    assert_eq!(script.reads.load(Ordering::SeqCst), 2);
    let log = rt.get_audit_log(None, 20);
    assert!(log
        .iter()
        .any(|e| e.action == "invoke_element" && e.action_payload.is_none()));
    assert!(!serde_json::to_string(&log).unwrap().contains("unsaved"));
}

#[test]
fn changed_tree_rejects_reused_element_path_before_sending() {
    let script = Arc::new(Script::default());
    let (rt, cid) = setup(script.clone());
    let (_, token) = rt
        .inspect_tree("agent", Some(&cid), window().window_id, 3, 100)
        .unwrap();
    script.renamed.store(true, Ordering::SeqCst);
    let result = invoke(
        &rt,
        &cid,
        &ActionOptions {
            tree_id: Some(token),
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(CoreError::TargetMismatch)));
    assert_eq!(script.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn replacing_an_adapter_invalidates_a_tree_even_with_identical_controls() {
    let previous = Arc::new(Script::default());
    let (rt, cid) = setup(previous.clone());
    let (_, tree_id) = rt
        .inspect_tree("agent", Some(&cid), window().window_id, 3, 100)
        .unwrap();
    let replacement = Arc::new(Script::default());
    rt.register_adapter(replacement.clone());
    let options = ActionOptions {
        tree_id: Some(tree_id),
        ..Default::default()
    };
    assert!(matches!(
        invoke(&rt, &cid, &options),
        Err(CoreError::TargetMismatch)
    ));
    assert_eq!(replacement.sends.load(Ordering::SeqCst), 0);
    assert_eq!(previous.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn dialog_elevation_requires_matching_known_observations_before_assignment() {
    let parent = window().window_id;
    let child = dialog().window_id;
    let check = |discovered, live, expected| {
        let (rt, cid) = setup(Arc::new(Script {
            dialog_observations: Some((discovered, live)),
            ..Default::default()
        }));
        for enabled in [false, true] {
            rt.set_dialog_policy(DialogInheritancePolicy {
                enabled,
                ..Default::default()
            });
            let locks = rt.list_locks();
            let checks = rt.kernel_status().checks_total;
            let err = rt
                .inherit_dialog("agent", parent, child, Some(&cid))
                .unwrap_err();
            assert_eq!(err, expected);
            assert_eq!(rt.kernel_status().checks_total, checks);
            assert_eq!(rt.list_locks(), locks);
            assert!(rt.resolve_window(child).unwrap().owner_agent.is_none());
        }
    };
    let elevated = WindowInfo {
        is_elevated: Some(true),
        ..dialog()
    };
    let unknown = WindowInfo {
        is_elevated: None,
        ..dialog()
    };
    check(
        elevated.clone(),
        elevated.clone(),
        CoreError::DialogInheritanceDenied {
            parent_window: parent,
            dialog_window: child,
            reason: "elevated dialogs never inherit permissions automatically".into(),
        },
    );
    for (discovered, live) in [
        (unknown.clone(), unknown.clone()),
        (unknown.clone(), dialog()),
        (dialog(), unknown.clone()),
        (unknown.clone(), elevated.clone()),
        (elevated.clone(), unknown),
        (dialog(), elevated.clone()),
        (elevated.clone(), dialog()),
        (
            elevated.clone(),
            WindowInfo {
                class_name: "Other".into(),
                ..elevated
            },
        ),
    ] {
        check(discovered, live, CoreError::TargetMismatch);
    }
}

#[test]
fn kernel_rejection_prevents_dialog_ownership_before_mutating_local_state() {
    let (rt, cid) = setup(Arc::new(Script::default()));
    rt.set_dialog_policy(DialogInheritancePolicy {
        enabled: true,
        ..Default::default()
    });
    let inherit = || rt.inherit_dialog("agent", window().window_id, dialog().window_id, Some(&cid));
    let original_locks = rt.list_locks();
    assert!(matches!(
        rt.kernel_gate()
            .check_step(&KernelRequest::EmergencyStop {
                reason: "fixture".into(),
            })
            .unwrap(),
        KernelDecision::Accept
    ));
    assert!(matches!(inherit(), Err(CoreError::KernelRejected { .. })));
    assert_eq!(rt.list_locks(), original_locks);
}

#[test]
fn stop_and_immediate_reset_cannot_restart_an_active_send() {
    for emergency in [false, true] {
        let (ready, started) = mpsc::sync_channel(1);
        let (proceed, waiting) = mpsc::sync_channel(1);
        let script = Arc::new(Script {
            barriers: Some((ready, Mutex::new(waiting))),
            ..Default::default()
        });
        let (rt, cid) = setup(script.clone());
        std::thread::scope(|scope| {
            let op = scope.spawn(|| invoke(&rt, &cid, &ActionOptions::default()));
            started.recv_timeout(Duration::from_secs(2)).unwrap();
            if emergency {
                rt.emergency_stop("test");
                rt.reset_emergency_stop();
            } else {
                rt.pause("agent");
                rt.resume("agent").unwrap();
            }
            proceed.send(()).unwrap();
            assert!(matches!(
                op.join().unwrap(),
                Err(CoreError::DeliveryUncertain { .. })
            ));
        });
        assert_eq!(script.sends.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn held_input_stays_on_original_adapter_even_after_replacement() {
    let original = Arc::new(Script::default());
    let replacement = Arc::new(Script::default());
    let (rt, cid) = setup(original.clone());
    let send = |action| rt.execute_action("agent", &cid, window().window_id, action, None, false);
    send(InputAction::KeyDown {
        key: "Shift".into(),
    })
    .unwrap();
    send(InputAction::MouseDown {
        x: 3,
        y: 5,
        button: MouseButton::Left,
    })
    .unwrap();
    rt.register_adapter(replacement.clone());
    assert!(matches!(
        send(InputAction::KeyUp {
            key: "Shift".into()
        }),
        Err(CoreError::TargetMismatch)
    ));
    assert_eq!(rt.emergency_stop("fixture"), 1);
    assert_eq!(rt.emergency_stop("again"), 0);
    assert_eq!(original.releases.load(Ordering::SeqCst), 2);
    assert_eq!(replacement.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn invalid_gesture_and_clipboard_chord_never_reach_adapter() {
    let script = Arc::new(Script::default());
    let (rt, cid) = setup(script.clone());
    let send = |action| rt.execute_action("agent", &cid, window().window_id, action, None, false);
    for (x, y) in [(100, 0), (0, -1), (i32::MIN, i32::MAX)] {
        assert!(matches!(
            send(InputAction::Drag {
                from_x: 1,
                from_y: 1,
                to_x: x,
                to_y: y,
                steps: 8,
                button: MouseButton::Left,
            }),
            Err(CoreError::InvalidCoordinate { .. })
        ));
    }
    for (modifier, key) in [
        ("ctrl", "X"),
        ("Command", "v"),
        ("Shift", "insert"),
        (" ctrl ", " V "),
        ("shift", "Del"),
        ("Ctrl", "ins"),
        ("x", "a"),
    ] {
        assert!(matches!(
            send(InputAction::PressKey {
                key: key.into(),
                modifiers: vec![modifier.into()]
            }),
            Err(CoreError::PermissionDenied { .. })
        ));
    }
    assert_eq!(script.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn release_invalidates_tree_even_when_same_agent_reacquires() {
    let script = Arc::new(Script::default());
    let (rt, cid) = setup(script.clone());
    let wid = window().window_id;
    let (_, token) = rt.inspect_tree("agent", Some(&cid), wid, 3, 100).unwrap();
    rt.release_window("agent", wid).unwrap();
    rt.acquire_window("agent", wid, Some(&cid)).unwrap();
    assert!(matches!(
        invoke(
            &rt,
            &cid,
            &ActionOptions {
                tree_id: Some(token),
                ..Default::default()
            }
        ),
        Err(CoreError::TargetMismatch)
    ));
    assert_eq!(script.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn waiting_resource_wakes_on_release_or_stop() {
    for stop in [true, false] {
        let (rt, _) = setup(Arc::new(Script::default()));
        let resource = ResourceKind::AppSession {
            app_name: "fixture".into(),
        };
        rt.acquire_resource(
            "agent",
            resource.clone(),
            LockMode::ExclusiveWrite,
            LockWaitPolicy::FailFast,
        )
        .unwrap();
        std::thread::scope(|scope| {
            let (ready, start) = mpsc::sync_channel(1);
            let (done, finish) = mpsc::sync_channel(1);
            let rt = &rt;
            let requested = resource.clone();
            scope.spawn(move || {
                ready.send(()).unwrap();
                let result = rt.acquire_resource(
                    "waiting",
                    requested,
                    LockMode::ExclusiveWrite,
                    LockWaitPolicy::WaitTimeout { timeout_ms: 3000 },
                );
                done.send(result).unwrap();
            });
            start.recv_timeout(Duration::from_secs(1)).unwrap();
            std::thread::sleep(Duration::from_millis(10));
            if stop {
                rt.emergency_stop("fixture");
            } else {
                assert!(rt.release_resource("agent", &resource));
            }
            let result = finish.recv_timeout(Duration::from_secs(1)).unwrap();
            if stop {
                assert!(matches!(result, Err(CoreError::EmergencyStopActive { .. })));
            } else {
                assert_eq!(result.unwrap().holder, "waiting");
            }
        });
    }
}

#[test]
fn chrome_strict_isolated_completes_native_win32_and_uia_flow_across_focus_change() {
    let script = Arc::new(Script {
        native_chrome: true,
        focus_changed: true,
        ..Default::default()
    });
    let rt = MouseRuntime::with_backend(Fixture(script.clone()), RuntimeConfig::default());
    let id = window().window_id;
    let cid = rt.create_cursor("agent", None, None, None).unwrap().cursor_id;
    rt.acquire_window("agent", id, Some(&cid)).unwrap();

    // Capabilities for normal Chrome in STRICT_ISOLATED must include Win32Message & UiAutomation.
    let caps = rt.get_capabilities(Some(id)).unwrap();
    let win32_caps = caps
        .iter()
        .find(|c| c.kind == BackendKind::Win32Message)
        .unwrap();
    assert!(win32_caps.supported_ops.contains(&AllowedOp::Click));
    assert!(win32_caps.supported_ops.contains(&AllowedOp::Scroll));
    assert!(win32_caps.supported_ops.contains(&AllowedOp::TypeText));
    assert!(win32_caps.supported_ops.contains(&AllowedOp::PressKey));
    let uia_caps = caps
        .iter()
        .find(|c| c.kind == BackendKind::UiAutomation)
        .unwrap();
    assert!(uia_caps.supported_ops.contains(&AllowedOp::InvokeElement));

    let gen_before = rt.interruption_generation("agent");

    // Step 1: Click activates Chrome to foreground as an app side effect, without pausing the agent.
    let first = rt
        .execute_action(
            "agent",
            &cid,
            id,
            InputAction::Click {
                x: 20,
                y: 30,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .unwrap();
    assert_eq!(first.backend, BackendKind::Win32Message);
    assert!(first.dispatched);
    assert!(first.side_effects.changed_foreground_window);
    assert!(first.side_effects.focus_warning.is_some());
    assert!(rt.get_state().paused_agents.is_empty());
    assert_eq!(rt.interruption_generation("agent"), gen_before);

    // Chrome staying foreground without physical human input must not trigger human preemption.
    for tick in [100u64, 200] {
        rt.inject_human_sample(HumanActivitySample {
            last_input_tick_ms: 1,
            foreground_hwnd: id.hwnd,
            cursor_root_hwnd: 999,
            cursor_pos: PointI32::new(500, 500),
            sampled_at_ms: tick,
            ..Default::default()
        });
    }
    assert!(rt.get_state().human_paused_agents.is_empty());

    // Step 2: Follow-up TypeText via Win32Message succeeds while Chrome remains foreground.
    let typed = rt
        .execute_action(
            "agent",
            &cid,
            id,
            InputAction::TypeText {
                text: "search query".into(),
                sensitive: false,
            },
            None,
            false,
        )
        .unwrap();
    assert_eq!(typed.backend, BackendKind::Win32Message);
    assert!(typed.dispatched);

    // Step 3: Follow-up InvokeElement via UiAutomation succeeds while Chrome remains foreground.
    let invoked = rt
        .execute_action(
            "agent",
            &cid,
            id,
            InputAction::InvokeElement {
                element_id: "uia:submit".into(),
                element_action: ElementAction::Invoke,
            },
            None,
            false,
        )
        .unwrap();
    assert_eq!(invoked.backend, BackendKind::UiAutomation);
    assert!(invoked.dispatched);

    // Step 4: Follow-up PressKey via Win32Message completes the task end-to-end.
    let pressed = rt
        .execute_action(
            "agent",
            &cid,
            id,
            InputAction::PressKey {
                key: "Enter".into(),
                modifiers: vec![],
            },
            None,
            false,
        )
        .unwrap();
    assert_eq!(pressed.backend, BackendKind::Win32Message);
    assert!(pressed.dispatched);

    assert_eq!(
        *script.steps.lock().unwrap(),
        [
            (101, "click"),
            (101, "type_text"),
            (101, "invoke_element"),
            (101, "press_key"),
        ]
    );
}

#[test]
fn target_activation_reports_warning_and_completes_follow_up_actions_without_pause() {
    let script = Arc::new(Script {
        focus_changed: true,
        ..Default::default()
    });
    let (rt, cid) = setup(script.clone());
    let id = window().window_id;
    let before = rt.interruption_generation("agent");
    let shot = || {
        rt.screenshot(
            "agent",
            Some(&cid),
            Some(id),
            CaptureTarget::Client,
            Default::default(),
        )
        .unwrap()
        .meta
        .unwrap()
        .snapshot_id
    };
    let snap = shot();
    let receipt = invoke(&rt, &cid, &ActionOptions::default()).unwrap();
    assert!(receipt.dispatched);
    assert!(receipt.side_effects.changed_foreground_window);
    assert!(receipt.side_effects.focus_warning.is_some());
    assert!(rt.get_state().paused_agents.is_empty());
    assert_eq!(rt.interruption_generation("agent"), before);

    // Another agent operating on a separate window continues unaffected.
    let other = rt.create_cursor("other", None, None, None).unwrap();
    rt.acquire_window("other", dialog().window_id, Some(&other.cursor_id))
        .unwrap();
    rt.execute_action(
        "other",
        &other.cursor_id,
        dialog().window_id,
        InputAction::Click {
            x: 8,
            y: 9,
            button: MouseButton::Left,
        },
        None,
        false,
    )
    .unwrap();

    // Even while the target stays in the foreground, follow-up actions complete without resume.
    let follow_up = rt
        .execute_action_if_current(
            "agent",
            &cid,
            id,
            InputAction::Click {
                x: 35,
                y: 45,
                button: MouseButton::Left,
            },
            Some(&snap),
            false,
            None,
            &ActionOptions::default(),
            before,
        )
        .unwrap();
    assert!(follow_up.dispatched);
    rt.execute_action(
        "agent",
        &cid,
        id,
        InputAction::PressKey {
            key: "Enter".into(),
            modifiers: vec![],
        },
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        *script.steps.lock().unwrap(),
        [
            (101, "invoke_element"),
            (102, "click"),
            (101, "click"),
            (101, "press_key")
        ]
    );
    let audit = rt.get_audit_log(None, 20);
    assert_eq!(audit.len(), 4);
    assert!(audit.iter().all(|e| e.error.is_none()));
}

#[test]
fn activation_never_overrides_human_stop_or_handoff() {
    for intervention in ["human", "pause", "stop", "handoff", "none"] {
        let script = Arc::new(Script {
            focus_changed: true,
            ..Default::default()
        });
        let (rt, cid) = setup(script.clone());
        let id = window().window_id;
        rt.execute_action(
            "agent",
            &cid,
            id,
            InputAction::Click {
                x: 8,
                y: 9,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .unwrap();
        let (_, token) = rt.inspect_tree("agent", Some(&cid), id, 3, 100).unwrap();
        match intervention {
            "human" => {
                // Active physical human input on the acquired window still pauses the agent.
                for tick in [1u32, 2, 3, 4, 5] {
                    rt.inject_human_sample(HumanActivitySample {
                        last_input_tick_ms: tick,
                        foreground_hwnd: id.hwnd,
                        cursor_root_hwnd: id.hwnd,
                        cursor_pos: PointI32::new(10 + tick as i32, 10),
                        mouse_button_active: Some(true),
                        sampled_at_ms: tick.into(),
                        ..Default::default()
                    });
                }
                assert_eq!(rt.get_state().human_paused_agents.len(), 1);
            }
            "pause" => rt.pause("agent"),
            "stop" => {
                rt.emergency_stop("fixture");
            }
            "handoff" => {
                rt.create_cursor("second", None, None, None).unwrap();
                rt.handoff_window("agent", "second", id, None, None, None, None)
                    .unwrap();
            }
            _ => {}
        }
        let result = invoke(
            &rt,
            &cid,
            &ActionOptions {
                tree_id: Some(token),
                ..Default::default()
            },
        );
        assert_eq!(result.is_ok(), intervention == "none", "{intervention}");
        assert_eq!(
            script.sends.load(Ordering::SeqCst),
            if intervention == "none" { 2 } else { 1 }
        );
    }
}

#[test]
fn paused_by_human_allows_readonly_screenshot_and_ui_tree_while_blocking_actions() {
    let script = Arc::new(Script {
        focus_changed: true,
        allow_one_shot: true,
        ..Default::default()
    });
    let (rt, cid) = setup(script.clone());
    let id = window().window_id;

    // Trigger PausedByHuman via active physical human click on the acquired window.
    for tick in [1u32, 2, 3] {
        rt.inject_human_sample(HumanActivitySample {
            last_input_tick_ms: tick,
            foreground_hwnd: id.hwnd,
            cursor_root_hwnd: id.hwnd,
            cursor_pos: PointI32::new(10 + tick as i32, 10),
            mouse_button_active: Some(true),
            sampled_at_ms: tick.into(),
            ..Default::default()
        });
    }
    assert_eq!(rt.get_state().human_paused_agents.len(), 1);

    // Input action MUST be blocked with PausedByHuman.
    assert!(matches!(
        rt.execute_action(
            "agent",
            &cid,
            id,
            InputAction::Click {
                x: 10,
                y: 10,
                button: MouseButton::Left,
            },
            None,
            false,
        ),
        Err(CoreError::PausedByHuman { .. })
    ));

    // Read-only observations (screenshot & UI tree) MUST still succeed while paused by human!
    let shot = rt.screenshot(
        "agent",
        Some(&cid),
        Some(id),
        CaptureTarget::Client,
        CaptureOptions::default(),
    );
    assert!(shot.is_ok(), "screenshot must remain allowed while paused_by_human: {shot:?}");
    let tree = rt.inspect_tree("agent", Some(&cid), id, 3, 100);
    assert!(tree.is_ok(), "get_ui_tree must remain allowed while paused_by_human: {tree:?}");
}

#[test]
fn region_condition_reads_only_the_requested_area_and_rejects_bad_bounds() {
    let rect = RectI32::new(22, 34, 30, 46);
    let script = Arc::new(Script {
        region: Some(rect),
        ..Default::default()
    });
    let (rt, cid) = setup(script.clone());
    let verify = |rect| {
        invoke(
            &rt,
            &cid,
            &ActionOptions {
                expect: Some(ActionExpectation::RegionChanged { rect }),
                timeout_ms: Some(0),
                ..Default::default()
            },
        )
    };
    assert!(verify(RectI32::new(0, 0, 101, 10)).is_err());
    assert_eq!(script.pixels.load(Ordering::SeqCst), 0);
    let result = verify(rect).unwrap();
    assert!(matches!(
        result.verification,
        VerificationStatus::Verified { .. }
    ));
    assert!(result.diff.unwrap().meaningful_change);
    assert_eq!(script.pixels.load(Ordering::SeqCst), 2);
    assert_eq!(script.sends.load(Ordering::SeqCst), 1);
    assert_eq!(script.reads.load(Ordering::SeqCst), 0);
}

#[test]
fn human_preemption_interrupts_ongoing_send_and_latches_pause() {
    let (ready, started) = mpsc::sync_channel(1);
    let (proceed, waiting) = mpsc::sync_channel(1);
    let script = Arc::new(Script {
        barriers: Some((ready, Mutex::new(waiting))),
        ..Default::default()
    });
    let (rt, cid) = setup(script.clone());
    let sample = |time, hwnd, pos, clicked| HumanActivitySample {
        last_input_tick_ms: time,
        foreground_hwnd: hwnd,
        cursor_pos: PointI32::new(pos, pos),
        cursor_root_hwnd: hwnd,
        mouse_button_active: Some(clicked),
        sampled_at_ms: u64::from(time) + 1000,
        ..Default::default()
    };
    assert!(rt
        .inject_human_sample(sample(1000, 321, 200, false))
        .is_empty());
    std::thread::scope(|scope| {
        let op = scope.spawn(|| invoke(&rt, &cid, &ActionOptions::default()));
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let changes = rt.inject_human_sample(sample(1200, window().hwnd, 10, true));
        proceed.send(()).unwrap();
        assert!(matches!(
            changes.as_slice(),
            [PreemptionTransition::PausedByHuman { .. }]
        ));
        assert!(matches!(
            op.join().unwrap(),
            Err(CoreError::DeliveryUncertain { .. })
        ));
    });
    assert_eq!(script.sends.load(Ordering::SeqCst), 1);
    assert_eq!(*script.stream_stops.lock().unwrap(), [Some("agent".into())]);
    assert!(matches!(
        invoke(&rt, &cid, &ActionOptions::default()),
        Err(CoreError::PausedByHuman { .. })
    ));
}

#[test]
fn preparation_cannot_restart_an_interrupted_request() {
    let script = Arc::new(Script::default());
    let (rt, cursor) = setup(script.clone());
    let id = window().window_id;
    let generation = rt.interruption_generation("agent");
    let turn = rt
        .begin_window_request(id, Some(&cursor), Some(("agent", generation)))
        .unwrap();
    let live = rt.resolve_window(id).unwrap();
    rt.pause("agent");
    rt.resume("agent").unwrap();
    assert!(matches!(
        rt.smooth_slide_cursor_if_current(
            "agent",
            &cursor,
            live.window_id,
            PointI32::new(4, 5),
            1,
            generation,
        ),
        Err(CoreError::TargetMismatch)
    ));
    assert!(matches!(
        rt.execute_action_if_current(
            "agent",
            &cursor,
            live.window_id,
            InputAction::Click {
                x: 4,
                y: 5,
                button: MouseButton::Left,
            },
            None,
            false,
            None,
            &ActionOptions::default(),
            generation,
        ),
        Err(CoreError::TargetMismatch)
    ));
    assert!(rt
        .wait_for_agent_if_current("agent", Duration::ZERO, generation)
        .is_err());
    assert_eq!(script.sends.load(Ordering::SeqCst), 0);
    drop(turn);
    assert!(
        invoke(&rt, &cursor, &ActionOptions::default())
            .unwrap()
            .dispatched
    );
    assert_eq!(script.sends.load(Ordering::SeqCst), 1);
}

#[test]
fn queued_observations_and_grants_expire_before_entering_the_backend() {
    let script = Arc::new(Script::default());
    let (rt, cursor) = setup(script.clone());
    let generation = rt.interruption_generation("agent");
    rt.pause("agent");
    rt.resume("agent").unwrap();
    let id = window().window_id;
    assert!(matches!(
        rt.screenshot_if_current(
            "agent",
            Some(&cursor),
            Some(id),
            CaptureTarget::Window,
            CaptureOptions::default(),
            DeliveryOptions::default(),
            generation,
        ),
        Err(CoreError::TargetMismatch)
    ));
    assert!(matches!(
        rt.inspect_tree_if_current("agent", Some(&cursor), id, 2, 2, generation),
        Err(CoreError::TargetMismatch)
    ));
    assert_eq!(script.reads.load(Ordering::SeqCst), 0);
    let other = dialog().window_id;
    assert!(matches!(
        rt.acquire_window_if_current("agent", other, None, false, generation),
        Err(CoreError::TargetMismatch)
    ));
    let resource = ResourceKind::Window { window_id: other };
    assert!(matches!(
        rt.acquire_resource_if_current(
            "agent",
            resource.clone(),
            LockMode::ExclusiveWrite,
            LockWaitPolicy::FailFast,
            generation,
        ),
        Err(CoreError::TargetMismatch)
    ));
    assert!(rt
        .acquire_resource(
            "other",
            resource,
            LockMode::ExclusiveWrite,
            LockWaitPolicy::FailFast
        )
        .is_ok());
}

#[test]
fn acquired_stream_requires_ownership_and_discards_late_frames_after_stop() {
    for emergency in [false, true] {
        let (ready, started) = mpsc::sync_channel(1);
        let (proceed, waiting) = mpsc::sync_channel(1);
        let script = Arc::new(Script {
            allow_one_shot: true,
            barriers: Some((ready, Mutex::new(waiting))),
            ..Default::default()
        });
        let (rt, cid) = setup(script.clone());
        let wid = window().window_id;
        let other = rt
            .screenshot(
                "other",
                None,
                Some(wid),
                CaptureTarget::Window,
                CaptureOptions::default(),
            )
            .unwrap();
        assert!(
            matches!(other.status, CaptureStatus::Unavailable { ref reason } if reason == "one-shot")
        );
        std::thread::scope(|scope| {
            let op = scope.spawn(|| {
                rt.screenshot(
                    "agent",
                    Some(&cid),
                    Some(wid),
                    CaptureTarget::Window,
                    CaptureOptions::default(),
                )
            });
            started.recv_timeout(Duration::from_secs(1)).unwrap();
            if emergency {
                rt.emergency_stop("fixture");
                rt.try_reset_emergency_stop().unwrap();
            } else {
                rt.pause("agent");
                rt.resume("agent").unwrap();
            }
            assert_eq!(
                *script.stream_stops.lock().unwrap(),
                [if emergency {
                    None
                } else {
                    Some("agent".into())
                }]
            );
            proceed.send(()).unwrap();
            assert!(matches!(op.join().unwrap(), Err(CoreError::TargetMismatch)));
        });
    }
}

#[test]
fn failed_reacquisition_preserves_ownership_and_process_exclusion() {
    let (rt, cid) = setup(Arc::new(Script::default()));
    let wid = window().window_id;
    let process = ResourceKind::Process { pid: wid.pid };
    let sibling = ResourceKind::Window { window_id: dialog().window_id };
    let lock = |agent: &str, resource: &ResourceKind| {
        rt.acquire_resource(agent, resource.clone(), LockMode::ExclusiveWrite, LockWaitPolicy::FailFast)
    };
    assert!(rt.acquire_window_opts("agent", wid, Some("missing"), true).is_err());
    assert!(invoke(&rt, &cid, &ActionOptions::default()).unwrap().dispatched);
    assert!(matches!(lock("other", &process), Err(CoreError::ResourceLocked { .. })));
    lock("other", &sibling).unwrap();
    assert!(rt.release_resource("other", &sibling));
    rt.acquire_window_opts("agent", wid, Some(&cid), true).unwrap();
    assert!(matches!(lock("other", &sibling), Err(CoreError::ResourceLocked { .. })));
    assert!(matches!(
        rt.handoff_window("agent", "other", wid, None, None, None, None),
        Err(CoreError::ResourceLocked { .. })
    ));
    assert!(rt.release_resource("agent", &process));
    lock("other", &sibling).unwrap();
    assert!(rt.release_resource("other", &sibling));
    assert!(rt.release_resource("agent", &ResourceKind::Window { window_id: wid }));
    assert!(rt.get_state().cursors.into_iter().all(|c| c.target_window.is_none()));
    lock("other", &process).unwrap();
}

#[test]
fn denied_assignment_or_handoff_keeps_the_original_task_and_permissions() {
    let (rt, cid) = setup(Arc::new(Script::default()));
    let wid = window().window_id;
    let restricted = AgentPermissions {
        allowed_apps: Some(vec!["another-app".into()]),
        ..Default::default()
    };
    assert!(matches!(
        rt.assign_window(
            "agent",
            wid,
            Some("rejected".into()),
            Some(restricted.clone()),
            None,
            None,
            true
        ),
        Err(CoreError::PermissionDenied { .. })
    ));
    rt.create_cursor("other", None, Some(restricted), None)
        .unwrap();
    assert!(matches!(
        rt.handoff_window("agent", "other", wid, None, None, None, None),
        Err(CoreError::PermissionDenied { .. })
    ));
    let original = rt
        .get_state()
        .cursors
        .into_iter()
        .find(|c| c.cursor_id == cid)
        .unwrap();
    assert!(original.task_id.is_none());
    assert_eq!(original.target_window, Some(wid));
    assert!(
        invoke(&rt, &cid, &ActionOptions::default())
            .unwrap()
            .dispatched
    );
}
