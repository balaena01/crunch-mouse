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
                    "Runtime.evaluate" => {
                        assert!(msg["params"]["expression"]
                            .as_str()
                            .unwrap()
                            .contains("password"));
                        json!({"result":{"type":"object","value":{"rects":[]}}})
                    }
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
    // A clean DOM scan keeps the pre-encoded JPEG fast path and is reported.
    let report = direct.redaction.as_ref().expect("CDP frames are checked");
    assert_eq!(
        (report.source.as_str(), report.masked_regions),
        ("cdp_dom_password", 0)
    );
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

#[test]
fn browser_ws_distinguishes_two_same_title_windows_maps_offset_dpi_and_falls_back() {
    use crunch_mouse_runtime::browser_cdp::{
        parse_devtools_active_port, BrowserCdpClient, DevToolsActivePort,
    };

    // 1. DevToolsActivePort parser validates port and WS path.
    let parsed =
        parse_devtools_active_port("9222\n/devtools/browser/abc-123\n").expect("valid file");
    assert_eq!(
        parsed,
        DevToolsActivePort {
            port: 9222,
            ws_path: "/devtools/browser/abc-123".into(),
        }
    );
    assert!(parse_devtools_active_port("0\n/devtools/browser/abc\n").is_none());
    assert!(parse_devtools_active_port("9222\nrelative/path\n").is_none());

    // 2. Spawn local mock Chromium browser-level WebSocket server with 2 same-title windows.
    let mock = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = mock.local_addr().unwrap().port();
    mock.set_nonblocking(true).unwrap();

    let recorded = Arc::new(Mutex::new(Vec::<(Option<String>, String, Value)>::new()));
    let recorded_srv = Arc::clone(&recorded);

    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            if let Ok((stream, _)) = mock.accept() {
                break stream;
            }
            assert!(Instant::now() < deadline, "timed out waiting for browser WS");
            std::thread::sleep(Duration::from_millis(1));
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            socket.read_exact(&mut b).unwrap();
            header.push(b[0]);
        }
        let header_str = String::from_utf8_lossy(&header);
        assert!(
            header_str.starts_with("GET /devtools/browser/mock-guid HTTP/1.1"),
            "unexpected handshake: {header_str}"
        );
        socket
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

        let send_ws = |sock: &mut std::net::TcpStream, body: &str| {
            let bytes = body.as_bytes();
            let mut frame = vec![0x81];
            if bytes.len() < 126 {
                frame.push(bytes.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(bytes);
            sock.write_all(&frame).unwrap();
        };

        loop {
            let mut h = [0u8; 2];
            if socket.read_exact(&mut h).is_err() {
                break;
            }
            let len_code = h[1] & 0x7f;
            let len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut b = [0u8; 2];
                    socket.read_exact(&mut b).unwrap();
                    usize::from(u16::from_be_bytes(b))
                }
                _ => {
                    let mut b = [0u8; 8];
                    socket.read_exact(&mut b).unwrap();
                    u64::from_be_bytes(b) as usize
                }
            };
            let mut mask = [0u8; 4];
            socket.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            socket.read_exact(&mut payload).unwrap();
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
            let msg: Value = serde_json::from_slice(&payload).unwrap();
            let id = msg["id"].as_u64().unwrap();
            let session_id = msg.get("sessionId").and_then(Value::as_str).map(str::to_string);
            let method = msg["method"].as_str().unwrap().to_string();
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            recorded_srv
                .lock()
                .unwrap()
                .push((session_id.clone(), method.clone(), params.clone()));

            let result = match method.as_str() {
                "Target.getTargets" => json!({
                    "targetInfos": [
                        { "targetId": "t-left-bg",  "type": "page", "title": "Aim Trainer" },
                        { "targetId": "t-left-vis", "type": "page", "title": "Aim Trainer" },
                        { "targetId": "t-right",    "type": "page", "title": "Aim Trainer" }
                    ]
                }),
                "Browser.getWindowForTarget" => match params["targetId"].as_str().unwrap_or("") {
                    "t-left-bg" | "t-left-vis" => json!({
                        "windowId": 101,
                        "bounds": { "left": 100, "top": 80, "width": 600, "height": 500, "windowState": "normal" }
                    }),
                    "t-right" => json!({
                        "windowId": 202,
                        "bounds": { "left": 800, "top": 80, "width": 600, "height": 500, "windowState": "normal" }
                    }),
                    _ => json!({}),
                },
                "Target.attachToTarget" => {
                    let tid = params["targetId"].as_str().unwrap();
                    json!({ "sessionId": format!("sid-{tid}") })
                }
                "Runtime.evaluate" => {
                    let vis = match session_id.as_deref() {
                        Some("sid-t-left-bg") => "hidden",
                        _ => "visible",
                    };
                    json!({ "result": { "type": "string", "value": vis } })
                }
                "Page.getLayoutMetrics" => json!({
                    // 900x660 physical content area at 150% DPI -> 600x440 CSS viewport.
                    "cssVisualViewport": { "clientWidth": 600.0, "clientHeight": 440.0 }
                }),
                "Input.dispatchMouseEvent" | "Input.insertText" | "Input.dispatchKeyEvent" => {
                    json!({})
                }
                _ => json!({}),
            };

            let mut reply = json!({ "id": id, "result": result });
            if let Some(sid) = session_id {
                reply["sessionId"] = json!(sid);
            }
            send_ws(&mut socket, &reply.to_string());
        }
    });

    // Two Chrome windows with IDENTICAL title ("Aim Trainer - Google Chrome") at 150% DPI (dpi=144),
    // positioned side-by-side so their bounds distinguish them unambiguously.
    let make_win = |hwnd: u64, phys_left: i32| {
        let id = WindowId::new(hwnd, 4242, 99_000);
        WindowInfo {
            window_id: id,
            canonical_id: id.canonical(),
            hwnd,
            pid: 4242,
            process_start_time_100ns: 99_000,
            app_name: "chrome.exe".into(),
            title: "Aim Trainer - Google Chrome".into(),
            class_name: "Chrome_WidgetWin_1".into(),
            window_rect: RectI32::new(phys_left, 120, phys_left + 900, 120 + 750),
            client_rect: RectI32::new(phys_left, 120, phys_left + 900, 120 + 750),
            dpi: 144, // 150% DPI (1.5x)
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![BackendKind::Cdp, BackendKind::Win32Message],
            is_elevated: Some(false),
        }
    };
    let left_win = make_win(0xA001, 150);   // DIP left=100, top=80, width=600, height=500
    let right_win = make_win(0xA002, 1200); // DIP left=800, top=80, width=600, height=500
    let content_in_client = RectI32::new(0, 90, 900, 750); // 90px tab+address bar top offset

    struct FixedFgProbe;
    impl SideEffectProbe for FixedFgProbe {
        fn foreground_window(&self) -> Option<u64> {
            Some(0x7777)
        }
    }

    let client = BrowserCdpClient::new();
    let ap = DevToolsActivePort {
        port,
        ws_path: "/devtools/browser/mock-guid".into(),
    };

    // Click inside left window web content: (300, 240) -> local (300, 150) -> CSS (200, 100).
    let out_left = client
        .execute_on_content(
            &ap,
            &left_win,
            None,
            content_in_client,
            &InputAction::Click {
                x: 300,
                y: 240,
                button: MouseButton::Left,
            },
            &|| Ok(()),
            &FixedFgProbe,
        )
        .unwrap();
    assert_eq!(out_left.backend, BackendKind::Cdp);
    assert!(out_left.dispatched);
    assert!(!out_left.side_effects.moved_physical_cursor);
    assert!(!out_left.side_effects.changed_foreground_window);

    // Second click on left window reuses cached binding (no extra Target.getTargets!).
    let out_left2 = client
        .execute_on_content(
            &ap,
            &left_win,
            None,
            content_in_client,
            &InputAction::Click {
                x: 600,
                y: 390,
                button: MouseButton::Left,
            },
            &|| Ok(()),
            &FixedFgProbe,
        )
        .unwrap();
    assert_eq!(out_left2.backend, BackendKind::Cdp);

    // Click + TypeText on right window: (450, 390) -> local (450, 300) -> CSS (300, 200).
    let out_right = client
        .execute_on_content(
            &ap,
            &right_win,
            None,
            content_in_client,
            &InputAction::Click {
                x: 450,
                y: 390,
                button: MouseButton::Left,
            },
            &|| Ok(()),
            &FixedFgProbe,
        )
        .unwrap();
    assert_eq!(out_right.backend, BackendKind::Cdp);

    let out_text = client
        .execute_on_content(
            &ap,
            &right_win,
            None,
            content_in_client,
            &InputAction::TypeText {
                text: "GG".into(),
                sensitive: false,
            },
            &|| Ok(()),
            &FixedFgProbe,
        )
        .unwrap();
    assert_eq!(out_text.backend, BackendKind::Cdp);

    // Click outside web content (in 90px tab/address bar at y=20) -> NoCompatibleBackend fallback!
    let outside = client.execute_on_content(
        &ap,
        &left_win,
        None,
        content_in_client,
        &InputAction::Click {
            x: 200,
            y: 20,
            button: MouseButton::Left,
        },
        &|| Ok(()),
        &FixedFgProbe,
    );
    assert!(matches!(outside, Err(CoreError::NoCompatibleBackend { .. })));

    // Closed/unreachable port -> NoCompatibleBackend (fast fallback + cooldown).
    let dead_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let dead_ap = DevToolsActivePort {
        port: dead_port,
        ws_path: "/devtools/browser/dead".into(),
    };
    let dead_res = client.execute_on_content(
        &dead_ap,
        &left_win,
        None,
        content_in_client,
        &InputAction::Click {
            x: 300,
            y: 240,
            button: MouseButton::Left,
        },
        &|| Ok(()),
        &FixedFgProbe,
    );
    assert!(matches!(dead_res, Err(CoreError::NoCompatibleBackend { .. })));

    drop(client);
    server.join().unwrap();

    let log = recorded.lock().unwrap();
    // Target.getTargets called once for left_win and once for right_win (NOT for left_win's 2nd click).
    let get_targets_count = log.iter().filter(|(_, m, _)| m == "Target.getTargets").count();
    assert_eq!(get_targets_count, 2);

    let left_presses: Vec<_> = log
        .iter()
        .filter(|(sid, m, p)| {
            sid.as_deref() == Some("sid-t-left-vis")
                && m == "Input.dispatchMouseEvent"
                && p["type"] == "mousePressed"
        })
        .collect();
    assert_eq!(left_presses.len(), 2);
    assert_eq!(left_presses[0].2["x"], json!(200.0));
    assert_eq!(left_presses[0].2["y"], json!(100.0));
    assert_eq!(left_presses[1].2["x"], json!(400.0));
    assert_eq!(left_presses[1].2["y"], json!(200.0));

    // Hidden background tab in left window must never receive mouse clicks.
    assert!(!log
        .iter()
        .any(|(sid, m, _)| sid.as_deref() == Some("sid-t-left-bg") && m == "Input.dispatchMouseEvent"));

    let right_presses: Vec<_> = log
        .iter()
        .filter(|(sid, m, p)| {
            sid.as_deref() == Some("sid-t-right")
                && m == "Input.dispatchMouseEvent"
                && p["type"] == "mousePressed"
        })
        .collect();
    assert_eq!(right_presses.len(), 1);
    assert_eq!(right_presses[0].2["x"], json!(300.0));
    assert_eq!(right_presses[0].2["y"], json!(200.0));

    assert!(log.iter().any(|(sid, m, p)| {
        sid.as_deref() == Some("sid-t-right")
            && m == "Input.insertText"
            && p["text"] == "GG"
    }));
}
