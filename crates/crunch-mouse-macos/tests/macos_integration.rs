#![cfg(target_os = "macos")]

use crunch_mouse_core::{
    BackendKind, CaptureStatus, CaptureTarget, CoreError, InputAction, InputBackend, MouseButton,
    OperationMode, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_macos::{
    MacAxBackend, MacosBackend, MacosRuntime, PlatformBackend, RuntimeConfig,
};
use crunch_mouse_runtime::CaptureOptions;

#[test]
fn macos_runtime_degrades_safely_on_headless_ci_without_tcc() {
    let runtime = MacosRuntime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: false,
        enable_human_monitor: false,
        disable_lean_kernel: true,
        ..Default::default()
    });

    let caps = runtime.platform_capabilities();
    assert_eq!(caps.platform_name, "macos");
    assert!(caps.supports_native_strict_isolated);
    assert!(!caps.supports_virtual_display_isolation);
    assert!(!caps.supports_overlay);

    // Must not panic even when running headless on macos-latest without TCC grants.
    let _windows = runtime.list_windows(false);
    let _monitors = runtime.backend().list_monitors();
    let sample = runtime.backend().sample_human_activity();
    assert!(sample.sampled_at_ms > 0);

    let missing = WindowId::from_native(0xFFFF_FFFE, 999_999, 1);
    assert!(matches!(
        runtime.resolve_window(missing),
        Err(CoreError::WindowNotFound { .. })
    ));

    // When Screen Recording TCC is not granted, desktop capture returns structured Unavailable.
    let perms = runtime.backend().tcc_permissions();
    if !perms.screen_recording_granted {
        let shot = runtime
            .screenshot(
                "macos-ci-agent",
                None,
                None,
                CaptureTarget::Desktop,
                CaptureOptions::default(),
            )
            .expect("screenshot must return structured CaptureResult without panicking");
        assert!(matches!(shot.status, CaptureStatus::Unavailable { .. }));
    }
}

#[test]
fn mac_ax_backend_rejects_physical_click_in_strict_isolated() {
    let ax = MacAxBackend::new();
    let wid = WindowId::from_native(123, std::process::id(), 1);
    let win = WindowInfo {
        window_id: wid,
        canonical_id: wid.canonical_with_prefix("mac"),
        hwnd: wid.native_id(),
        pid: wid.pid,
        process_start_time_100ns: wid.process_start_time_100ns,
        app_name: "TestApp".into(),
        title: "Test".into(),
        class_name: "CGWindowLayer:0".into(),
        window_rect: RectI32::new(0, 0, 800, 600),
        client_rect: RectI32::new(0, 0, 800, 600),
        dpi: 96,
        visible: true,
        minimized: false,
        owner_agent: None,
        available_backends: vec![BackendKind::MacAx],
        is_elevated: Some(false),
    };

    let err = ax
        .execute(
            &win,
            &InputAction::Click {
                x: 20,
                y: 20,
                button: MouseButton::Left,
            },
        )
        .unwrap_err();
    assert!(matches!(err, CoreError::NoCompatibleBackend { .. }));
    assert_eq!(MacosBackend::new().platform_name(), "macos");
}
