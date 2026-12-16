//! A loopback-only fixture on a kernel-assigned port, with no actual browser or OS input.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crunch_mouse_core::*;
use crunch_mouse_runtime::*;
use serde_json::{json, Value};

fn browser() -> WindowInfo {
    let id = WindowId::from_native(19, 21, 22);
    WindowInfo {
        window_id: id,
        canonical_id: id.canonical(),
        hwnd: id.native_id(),
        pid: id.pid,
        process_start_time_100ns: id.process_start_time_100ns,
        app_name: "chromium".into(),
        title: "Fixture - Chromium".into(),
        class_name: "Mock".into(),
        visible: true,
        minimized: false,
        window_rect: RectI32::new(0, 0, 800, 600),
        client_rect: RectI32::new(0, 0, 800, 600),
        dpi: 192,
        owner_agent: None,
        available_backends: vec![BackendKind::Cdp],
        is_elevated: Some(false),
    }
}

fn endpoint(port: u16) -> CdpEndpointConfig {
    CdpEndpointConfig {
        endpoint_id: "mock".into(),
        host: "127.0.0.1".into(),
        port,
        matched_apps: vec!["chromium".into()],
        title_filter: None,
    }
}

#[test]
fn dedicated_ports_require_the_original_process_even_with_identical_titles() {
    let cdp = CdpBackend::new();
    let mut a = browser();
    let mut b = browser();
    b.pid = 31;
    b.window_id = WindowId::new(20, 31, 22);
    let owner = |port| match port {
        10 => Some((21, 22)),
        11 => Some((31, 22)),
        _ => None,
    };
    assert!(cdp.register_process_endpoint(endpoint(12), owner).is_err());
    cdp.register_process_endpoint(endpoint(10), owner).unwrap();
    assert!(cdp.register_endpoint(endpoint(10)).is_err());
    cdp.register_process_endpoint(
        CdpEndpointConfig {
            endpoint_id: "other".into(),
            ..endpoint(11)
        },
        owner,
    )
    .unwrap();
    assert_eq!(cdp.resolve_endpoint(&a).unwrap().unwrap().port, 10);
    assert_eq!(cdp.resolve_endpoint(&b).unwrap().unwrap().port, 11);
    a.window_id.process_start_time_100ns += 1;
    assert!(cdp.resolve_endpoint(&a).unwrap().is_none());
}

#[test]
fn cdp_selection_probes_once_and_dispatch_rechecks_the_owner() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static PROBES: AtomicUsize = AtomicUsize::new(0);
    let cdp = CdpBackend::new();
    cdp.register_process_endpoint(endpoint(10), |_| {
        (PROBES.fetch_add(1, Ordering::SeqCst) < 2).then_some((21, 22))
    })
    .unwrap();
    let routes: Vec<Box<dyn InputBackend>> = vec![Box::new(cdp)];
    let win = browser();
    let action = InputAction::Click {
        x: 1,
        y: 2,
        button: MouseButton::Left,
    };
    let selected =
        BackendSelector::select_candidates(&routes, OperationMode::StrictIsolated, &win, &action);
    assert_eq!(selected.len(), 1);
    assert_eq!(PROBES.load(Ordering::SeqCst), 2);
    assert!(matches!(
        selected[0].execute(&win, &action),
        Err(CoreError::TargetMismatch)
    ));
    assert_eq!(PROBES.load(Ordering::SeqCst), 3);
}

#[test]
fn dedicated_listener_disappearing_or_changing_owner_blocks_existing_route() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static PID: AtomicU32 = AtomicU32::new(21);
    let cdp = CdpBackend::new();
    cdp.register_process_endpoint(endpoint(10), |_| {
        let pid = PID.load(Ordering::SeqCst);
        (pid != 0).then_some((pid, 22))
    })
    .unwrap();
    let original = browser();
    assert!(cdp.resolve_endpoint(&original).unwrap().is_some());
    for pid in [0, 31] {
        PID.store(pid, Ordering::SeqCst);
        assert!(matches!(
            cdp.resolve_endpoint(&original),
            Err(CoreError::TargetMismatch)
        ));
        assert!(cdp.capabilities(&original).supported_ops.is_empty());
    }
    let mut replacement = original;
    replacement.window_id.pid = 31;
    replacement.pid = 31;
    assert!(cdp.resolve_endpoint(&replacement).unwrap().is_none());
}

#[test]
fn ambiguous_registration_never_selects_the_first_endpoint() {
    let cdp = CdpBackend::new();
    cdp.register_endpoint(endpoint(1)).unwrap();
    cdp.register_endpoint(CdpEndpointConfig {
        endpoint_id: "other".into(),
        ..endpoint(2)
    })
    .unwrap();
    assert!(matches!(
        cdp.resolve_endpoint(&browser()),
        Err(CoreError::TargetMismatch)
    ));
}

#[test]
fn one_pinned_connection_scales_input_and_rejects_a_changed_viewport() {
    let mock = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = mock.local_addr().unwrap().port();
    mock.set_nonblocking(true).unwrap();
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events = calls.clone();
    let jpeg = encode_jpeg(
        &RgbaImage {
            width: 400,
            height: 300,
            data: vec![71; 400 * 300 * 4],
        },
        72,
    )
    .unwrap();
    let jpeg_data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(4);
        let png = encode_png(&RgbaImage {
            width: 200,
            height: 150,
            data: vec![107; 200 * 150 * 4],
        })
        .unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let mut metrics = 0;
        for request in 0..2 {
            let mut socket = loop {
                if let Ok((stream, _)) = mock.accept() {
                    break stream;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut header = vec![];
            while !header.ends_with(b"\r\n\r\n") {
                let mut b = [0];
                socket.read_exact(&mut b).unwrap();
                header.push(b[0]);
            }
            if request == 0 {
                let body = json!([{"id":"1","type":"page","title":"Fixture",
                    "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/1")}])
                .to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                continue;
            }
            socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
            loop {
                let mut h = [0; 2];
                if socket.read_exact(&mut h).is_err() {
                    break;
                }
                let mut n = usize::from(h[1] & 127);
                if n == 126 {
                    socket.read_exact(&mut h).unwrap();
                    n = usize::from(u16::from_be_bytes(h));
                }
                let mut mask = [0; 4];
                socket.read_exact(&mut mask).unwrap();
                let mut payload = vec![0u8; n];
                socket.read_exact(&mut payload).unwrap();
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
                let msg: Value = serde_json::from_slice(&payload).unwrap();
                let result = match msg["method"].as_str().unwrap() {
                    "Page.getLayoutMetrics" => {
                        metrics += 1;
                        json!({"cssVisualViewport":{"clientWidth":400,"clientHeight":300,
                            "scale":1, "pageY":if metrics > 3 { 50 } else { 0 }}})
                    }
                    "Page.captureScreenshot" if msg["params"]["format"] == "jpeg" => {
                        assert_eq!(msg["params"]["quality"], 72);
                        json!({"data":jpeg_data})
                    }
                    "Page.captureScreenshot" => json!({"data":encoded}),
                    "Target.getTargets" => {
                        json!({"targetInfos":[{"type":"page","title":"Fixture","targetId":"1"}]})
                    }
                    "Input.dispatchMouseEvent" => json!({}),
                    _ => panic!("Unexpected mock request"),
                };
                let reply = json!({"id":msg["id"],"result":result}).to_string();
                events.lock().unwrap().push(msg);
                let mut frame = vec![0x81];
                if reply.len() >= 126 {
                    frame.push(126);
                    frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                } else {
                    frame.push(reply.len() as u8);
                }
                frame.extend_from_slice(reply.as_bytes());
                socket.write_all(&frame).unwrap();
            }
        }
    });
    let backend = StubPlatformBackend::new("test");
    let win = browser();
    backend.register_window(win.clone());
    let rt = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            enable_hotkey: false,
            enable_human_monitor: false,
            enable_overlay: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );
    rt.register_cdp_endpoint(endpoint(port)).unwrap();
    let cid = rt.create_cursor("a", None, None, None).unwrap().cursor_id;
    rt.acquire_window("a", win.window_id, Some(&cid)).unwrap();
    let (direct, transfer) = rt
        .screenshot_with_delivery(
            "a",
            Some(&cid),
            Some(win.window_id),
            CaptureTarget::Client,
            CaptureOptions {
                format: ImageFormat::Jpeg,
                quality: 72,
                ..Default::default()
            },
            DeliveryOptions {
                include_diff: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(transfer, FrameTransfer::Full);
    assert_eq!(direct.png_bytes, jpeg);
    assert_eq!(
        direct.meta.as_ref().unwrap().image_size,
        SizeU32::new(400, 300)
    );
    let capture = rt
        .screenshot(
            "a",
            Some(&cid),
            Some(win.window_id),
            CaptureTarget::Client,
            CaptureOptions {
                max_width: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
    let meta = capture.meta.unwrap();
    assert_eq!(meta.image_size, SizeU32::new(200, 150));
    for p in [PointF64::new(200.0, 0.0), PointF64::new(-0.1, 1.0)] {
        assert!(rt
            .resolve_point(
                &win,
                p,
                CoordinateSpace::CaptureImage,
                Some(&meta.snapshot_id)
            )
            .is_err());
    }
    assert_eq!(
        rt.resolve_point(
            &win,
            PointF64::new(1.0, 1.0),
            CoordinateSpace::Normalized,
            Some(&meta.snapshot_id)
        )
        .unwrap()
        .0,
        PointI32::new(799, 599)
    );
    let (p, _) = rt
        .resolve_point(
            &win,
            PointF64::new(100.0, 75.0),
            CoordinateSpace::CaptureImage,
            Some(&meta.snapshot_id),
        )
        .unwrap();
    let click = || {
        rt.execute_action(
            "a",
            &cid,
            win.window_id,
            InputAction::Click {
                x: p.x,
                y: p.y,
                button: MouseButton::Left,
            },
            Some(&meta.snapshot_id),
            false,
        )
    };
    assert!(matches!(
        click().unwrap().verification,
        VerificationStatus::Unverified { .. }
    ));
    assert!(matches!(click(), Err(CoreError::TargetMismatch)));
    rt.pause("a");
    rt.resume("a").unwrap();
    let events = rt.get_events(None, 100).len();
    assert!(matches!(click(), Err(CoreError::TargetMismatch)));
    assert_eq!(rt.get_events(None, 100).len(), events);
    drop(rt);
    server.join().unwrap();
    let calls = calls.lock().unwrap();
    let full = calls
        .iter()
        .find(|v| v["method"] == "Page.captureScreenshot" && v["params"]["format"] == "jpeg")
        .unwrap();
    assert_eq!(full["params"]["clip"]["width"], 400.0);
    assert_eq!(full["params"]["clip"]["height"], 300.0);
    assert_eq!(full["params"]["clip"]["scale"], 1.0);
    assert_eq!(
        calls
            .iter()
            .filter(|v| v["method"] == "Target.getTargets")
            .count(),
        3
    );
    assert_eq!(
        calls
            .iter()
            .find(|v| v["method"] == "Page.captureScreenshot" && v["params"]["format"] == "png")
            .unwrap()["params"]["clip"]["scale"],
        0.5
    );
    let input = calls
        .iter()
        .filter(|v| v["method"] == "Input.dispatchMouseEvent")
        .collect::<Vec<_>>();
    assert_eq!(input.len(), 3);
    assert_eq!(input[1]["params"]["x"], 200.0);
    assert_eq!(input[1]["params"]["y"], 150.0);
}
