//! Synthetic app bridge, with no installed app, external endpoint or desktop access.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use crunch_mouse_core::*;
use crunch_mouse_runtime::{JsonRpcAppAdapter, JsonRpcAppAdapterConfig};
use serde_json::{json, Value};

fn adapter(port: u16) -> JsonRpcAppAdapter {
    JsonRpcAppAdapter::new(JsonRpcAppAdapterConfig {
        adapter_id: "draw".into(),
        name: "drawing fixture".into(),
        host: "127.0.0.1".into(),
        port,
        path: "/rpc".into(),
        matched_apps: vec!["paint".into()],
        semantic_actions: vec![
            "select_layer".into(),
            "set_zoom".into(),
            "invoke_operator".into(),
        ],
        auth_token: None,
    })
    .unwrap()
}

fn window() -> WindowInfo {
    let id = WindowId::from_native(7, 9, 11);
    WindowInfo {
        window_id: id,
        canonical_id: id.canonical(),
        hwnd: id.native_id(),
        pid: id.pid,
        process_start_time_100ns: id.process_start_time_100ns,
        app_name: "paint".into(),
        title: "Fixture".into(),
        class_name: "Mock".into(),
        window_rect: RectI32::new(0, 0, 800, 600),
        client_rect: RectI32::new(0, 0, 800, 600),
        dpi: 96,
        visible: true,
        minimized: false,
        owner_agent: None,
        is_elevated: Some(false),
        available_backends: vec![BackendKind::AppAdapter],
    }
}

fn select(id: &str, value: &str) -> InputAction {
    InputAction::InvokeElement {
        element_id: id.to_owned(),
        element_action: ElementAction::SetValue {
            value: value.to_owned(),
        },
    }
}

#[test]
fn adapter_rejects_wrong_namespace_unknown_verbs_and_invalid_arguments_before_connect() {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let bridge = adapter(socket.local_addr().unwrap().port());
    assert_eq!(bridge.info().semantic_actions, ["select_layer", "set_zoom"]);
    for action in [
        select("adapter:other:select_layer", "fixture"),
        select("adapter:draw:select_tab", "fixture"),
        select("adapter:draw:invoke_operator", "fixture"),
        select("adapter:draw:set_zoom", "NaN"),
        select("adapter:draw:set_zoom", "-1"),
        select("adapter:draw:select_layer", "\n"),
    ] {
        assert!(matches!(
            bridge.execute(&window(), &action),
            Err(CoreError::TargetMismatch)
        ));
    }
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn adapter_receipts_bind_the_target_and_incomplete_delivery_is_terminal() {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let bridge = adapter(socket.local_addr().unwrap().port());
    let server = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(5);
        for n in 1..=4 {
            let mut stream = loop {
                if let Ok((s, _)) = socket.accept() {
                    break s;
                }
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(1));
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(len) = line.strip_prefix("Content-Length: ") {
                    length = len.trim().parse::<usize>().unwrap();
                }
            }
            assert!((1..4096).contains(&length));
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            let msg: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(msg["id"], n);
            assert_eq!(msg["method"], "crunch_mouse.execute");
            assert_eq!(
                msg["params"]["action"],
                json!({
                    "action":"semantic", "operation":"select_layer", "value":"背景"
                })
            );
            if n == 4 {
                continue;
            } // The server handled the command but the reply was lost.
            let mut receipt = json!({
                "jsonrpc":"2.0", "id":n, "result":{
                    "adapter_id":"draw", "window_id":window().window_id.canonical(),
                    "operation":"select_layer", "ok":true, "evidence":"layer_selected"
                }
            });
            if n == 2 {
                receipt["result"]["window_id"] = json!("wrong");
            }
            if n == 3 {
                receipt["id"] = json!(9);
            }
            let body = receipt.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let send = || bridge.execute(&window(), &select("adapter:draw:select_layer", "背景"));
    assert_eq!(
        send().unwrap().verification,
        VerificationStatus::Verified {
            evidence: "layer_selected".into()
        }
    );
    for _ in 0..3 {
        assert!(matches!(send(), Err(CoreError::DeliveryUncertain { .. })));
    }
    server.join().unwrap();
}

#[test]
fn non_interfering_adapter_never_reports_moved_physical_cursor_during_human_mouse_move() {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Arc;
    use crunch_mouse_runtime::SideEffectProbe;

    struct MovingHumanCursorProbe(AtomicI32);
    impl SideEffectProbe for MovingHumanCursorProbe {
        fn physical_cursor_pos(&self) -> Option<PointI32> {
            let x = self.0.fetch_add(40, Ordering::SeqCst);
            Some(PointI32::new(x, 120))
        }
        fn foreground_window(&self) -> Option<u64> {
            Some(0x9999)
        }
    }

    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    let bridge = JsonRpcAppAdapter::with_probe(
        JsonRpcAppAdapterConfig {
            adapter_id: "draw".into(),
            name: "drawing fixture".into(),
            host: "127.0.0.1".into(),
            port,
            path: "/rpc".into(),
            matched_apps: vec!["paint".into()],
            semantic_actions: vec!["select_layer".into()],
            auth_token: None,
        },
        Arc::new(MovingHumanCursorProbe(AtomicI32::new(100))),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = socket.accept().unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(len) = line.strip_prefix("Content-Length: ") {
                length = len.trim().parse().unwrap();
            }
        }
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "adapter_id": "draw",
                "window_id": window().window_id.canonical(),
                "operation": "select_layer",
                "ok": true,
                "evidence": "ok"
            }
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });

    let outcome = bridge
        .execute(&window(), &select("adapter:draw:select_layer", "背景"))
        .unwrap();
    assert!(outcome.dispatched);
    assert!(
        !outcome.side_effects.moved_physical_cursor,
        "human physical mouse movement during non-interfering dispatch must not set moved_physical_cursor"
    );
    assert!(!outcome.side_effects.changed_foreground_window);
    server.join().unwrap();
}
