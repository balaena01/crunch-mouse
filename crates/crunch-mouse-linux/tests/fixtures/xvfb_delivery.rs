//! Explicitly selected Linux-only fixture. Never use an inherited display or a real application.
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crunch_mouse_core::{BackendKind, CoreError, InputAction, MouseButton, OperationMode};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_DEPTH_FROM_PARENT;

use super::{find_free_display_number, ServerIdentity, VirtualDisplayKind};
use crate::{LinuxBackend, MouseRuntime, RuntimeConfig, X11Client};

struct OwnedServer(Child);

impl Drop for OwnedServer {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn start() -> (OwnedServer, X11Client) {
    for name in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DBUS_SESSION_BUS_ADDRESS",
        "CRUNCH_MOUSE_ISOLATED_DISPLAY",
    ] {
        assert!(
            std::env::var_os(name).is_none(),
            "Refusing inherited desktop configuration"
        );
    }
    let scratch = std::path::PathBuf::from(std::env::var_os("CRUNCH_SCRATCH").expect("scratch"));
    assert!(scratch.is_absolute() && scratch.is_dir());
    assert_eq!(
        std::env::var_os("XAUTHORITY").unwrap(),
        scratch.join("no-x-auth").as_os_str()
    );
    assert!(!scratch.join("no-x-auth").exists());
    let first = 20000 + std::process::id() % 20000;
    let number = find_free_display_number(first, first + 32).expect("private display number");
    let display = format!(":{number}");
    // Use only Linux's abstract Unix listener. Do not create a filesystem listener or
    // probe any existing server. The kernel reserves the bind address until process exit.
    let mut child = OwnedServer(
        Command::new("/usr/bin/Xvfb")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &scratch)
            .env("TMPDIR", &scratch)
            .current_dir(&scratch)
            .arg(&display)
            .args([
                "-screen",
                "0",
                "480x260x24",
                "-nolisten",
                "tcp",
                "-nolisten",
                "unix",
                "-nolock",
                "-nopn",
                "-noreset",
                "-displayfd",
                "1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start dedicated Xvfb"),
    );
    let pipe = child.0.stdout.take().unwrap();
    let (ready, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(pipe).read_line(&mut line);
        let _ = ready.send(line.trim().parse::<u32>().ok());
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(4)).unwrap(),
        Some(number),
        "Xvfb did not confirm the requested display"
    );
    reader.join().unwrap();
    assert!(child.0.try_wait().unwrap().is_none());
    assert!(!std::path::Path::new(&format!("/tmp/.X11-unix/X{number}")).exists());
    let client = X11Client::connect(Some(&display)).expect("connect only to the new display");
    let peer = ServerIdentity::connected(&client.conn).expect("local socket peer");
    assert_eq!(peer.pid, child.0.id());
    assert_eq!(peer.kind, VirtualDisplayKind::Xvfb);
    assert_eq!(
        peer.start,
        crate::get_process_start_time_100ns(child.0.id())
    );
    assert_ne!(peer.start, 0);
    assert!(client
        .conn
        .query_tree(client.root)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .is_empty());
    (child, client)
}

fn fake_window(client: &X11Client, x: i16) -> u32 {
    let conn = &client.conn;
    let id = conn.generate_id().unwrap();
    let mask = EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::POINTER_MOTION;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        id,
        client.root,
        x,
        16,
        180,
        110,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(mask),
    )
    .unwrap()
    .check()
    .unwrap();
    let pid = conn
        .intern_atom(false, b"_NET_WM_PID")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        id,
        pid,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    )
    .unwrap()
    .check()
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        id,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"fixture",
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(id).unwrap().check().unwrap();
    id
}

#[derive(Default, Debug, PartialEq)]
struct Received {
    down: u32,
    up: u32,
    key_down: u32,
    key_up: u32,
    motion: u32,
}

fn drain(conn: &RustConnection, windows: [u32; 2]) -> [Received; 2] {
    // The sender checks XTest requests. This round trip drains the receiving connection.
    conn.get_input_focus().unwrap().reply().unwrap();
    let mut counts = [Received::default(), Received::default()];
    while let Some(ev) = conn.poll_for_event().unwrap() {
        let (id, kind) = match ev {
            Event::ButtonPress(e) => (e.event, 0),
            Event::ButtonRelease(e) => (e.event, 1),
            Event::KeyPress(e) => (e.event, 2),
            Event::KeyRelease(e) => (e.event, 3),
            Event::MotionNotify(e) => (e.event, 4),
            Event::Error(_) => panic!("X11 error"),
            _ => continue,
        };
        let count = &mut counts[windows
            .iter()
            .position(|w| *w == id)
            .expect("unknown recipient")];
        match kind {
            0 => count.down += 1,
            1 => count.up += 1,
            2 => count.key_down += 1,
            3 => count.key_up += 1,
            _ => count.motion += 1,
        }
    }
    counts
}

#[test]
#[ignore = "Requires a dedicated Xvfb and an isolated environment with CRUNCH_SCRATCH"]
fn private_xvfb_two_window_delivery_and_stop() {
    let (mut server, client) = start();
    let backend = LinuxBackend::with_display(None);
    backend
        .try_attach_isolated_display(&client.display_name)
        .unwrap();
    assert!(backend.is_active_display_isolated());
    let identity = ServerIdentity::connected(&client.conn).unwrap();
    assert_eq!(
        backend
            .registry()
            .peers
            .lock()
            .unwrap()
            .get(&client.display_name),
        Some(&identity)
    );
    let ids = [fake_window(&client, 16), fake_window(&client, 278)];
    let rt = MouseRuntime::with_backend(
        backend,
        RuntimeConfig {
            mode: OperationMode::StrictIsolated,
            disable_lean_kernel: true,
            enable_human_monitor: false,
            enable_overlay: false,
            enable_hotkey: false,
            ..Default::default()
        },
    );
    let bind = |id| {
        let win = client.window_info(id, true, &|_| None).unwrap();
        assert_eq!(win.pid, std::process::id());
        let cursor = rt.create_cursor("fixture", None, None, None).unwrap();
        rt.acquire_window("fixture", win.window_id, Some(&cursor.cursor_id))
            .unwrap();
        (win.window_id, cursor.cursor_id)
    };
    let targets = [bind(ids[0]), bind(ids[1])];
    let send = |i: usize, action| {
        rt.execute_action("fixture", &targets[i].1, targets[i].0, action, None, false)
    };
    let click = || InputAction::Click {
        x: 22,
        y: 31,
        button: MouseButton::Left,
    };
    assert_eq!(
        drain(&client.conn, ids),
        [Received::default(), Received::default()]
    );
    send(0, InputAction::Move { x: 8, y: 9 }).unwrap();
    assert_eq!(
        drain(&client.conn, ids),
        [
            Received {
                motion: 1,
                ..Default::default()
            },
            Received::default(),
        ]
    );
    for i in 0..2 {
        let start = Instant::now();
        let receipt = send(i, click()).unwrap();
        assert_eq!(receipt.backend, BackendKind::VirtualDisplayInput);
        send(
            i,
            InputAction::PressKey {
                key: "a".into(),
                modifiers: vec![],
            },
        )
        .unwrap();
        let counts = drain(&client.conn, ids);
        println!(
            "target {i} click+key including receipt {} us: {counts:?}",
            start.elapsed().as_micros()
        );
        let got = &counts[i];
        assert_eq!((got.down, got.up, got.key_down, got.key_up), (1, 1, 1, 1));
        assert_eq!(got.motion, 1);
        assert_eq!(counts[1 - i], Received::default());
    }
    send(
        0,
        InputAction::MouseDown {
            x: 31,
            y: 33,
            button: MouseButton::Left,
        },
    )
    .unwrap();
    send(
        0,
        InputAction::KeyDown {
            key: "Shift".into(),
        },
    )
    .unwrap();
    let before = drain(&client.conn, ids);
    assert_eq!((before[0].down, before[0].key_down), (1, 1));
    assert_eq!(before[1], Received::default());
    let held_mask =
        x11rb::protocol::xproto::KeyButMask::BUTTON1 | x11rb::protocol::xproto::KeyButMask::SHIFT;
    let mask = || {
        client
            .conn
            .query_pointer(client.root)
            .unwrap()
            .reply()
            .unwrap()
            .mask
    };
    assert_eq!(mask() & held_mask, held_mask);
    assert!(send(1, click()).is_err());
    let start = Instant::now();
    assert_eq!(rt.emergency_stop("fixture"), 1);
    let releases = drain(&client.conn, ids);
    println!(
        "stop including observed releases {} us: {releases:?}",
        start.elapsed().as_micros()
    );
    assert_eq!(
        releases[0],
        Received {
            up: 1,
            key_up: 1,
            ..Default::default()
        }
    );
    assert_eq!(releases[1], Received::default());
    assert_eq!(u16::from(mask() & held_mask), 0);
    for i in 0..2 {
        assert!(matches!(
            send(i, click()),
            Err(CoreError::EmergencyStopActive { .. })
        ));
    }
    let stopped = drain(&client.conn, ids);
    assert_eq!(stopped, [Received::default(), Received::default()]);
    println!("after stop: {stopped:?}");
    assert!(server.0.try_wait().unwrap().is_none());
    drop(rt);
    drop(client);
    drop(server);
}
