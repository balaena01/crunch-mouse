use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crunch_mouse_runtime::{HotkeyConfig, HotkeyHost};
use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::xproto::{
    ClientMessageData, ClientMessageEvent, ConnectionExt as X11ConnectionExt, CreateWindowAux,
    EventMask, GrabMode, ModMask, Window, WindowClass, CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event as X11Event;
use x11rb::rust_connection::RustConnection;
use zbus::blocking::{Connection as DbusConnection, Proxy as DbusProxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::hotkey_map::{
    expand_x11_lock_masks, find_keycode_in_mapping, map_hotkey_config_to_linux,
    x11_state_matches_modifiers, LinuxHotkeySpec,
};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const SHORTCUT_ID: &str = "crunch_mouse_emergency_stop";
const PORTAL_TIMEOUT: Duration = Duration::from_secs(2);

static PORTAL_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

enum HotkeyBackendState {
    X11 {
        conn: Arc<RustConnection>,
        wake_win: Window,
        wake_atom: u32,
        stop_flag: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    },
    WaylandPortal {
        conn: DbusConnection,
        session_path: OwnedObjectPath,
        stop_flag: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    },
}

/// Linux global emergency-stop hotkey listener (FR-027).
///
/// - On X11: grabs the configured key + modifiers on the root window across all 4
///   `NumLock`/`CapsLock` combinations (`0`, `M2`, `LOCK`, `M2|LOCK`), listens on a dedicated
///   thread, and cleanly calls `ungrab_key` on `Drop`.
/// - On pure Wayland (when no X11 `DISPLAY` is active): probes and binds via
///   `org.freedesktop.portal.GlobalShortcuts`, degrading safely to `None` when the portal is
///   absent or the environment is headless.
pub struct LinuxHotkeyManager {
    registered: bool,
    state: HotkeyBackendState,
}

impl LinuxHotkeyManager {
    /// Starts an X11 global hotkey grab on `display_name` (or falls back to the Wayland
    /// `org.freedesktop.portal.GlobalShortcuts` portal when `display_name` is `None`).
    pub fn start(
        display_name: Option<&str>,
        config: HotkeyConfig,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Self> {
        let spec = map_hotkey_config_to_linux(config)?;
        if display_name.is_none() || crate::wayland::wayland_session() {
            return Self::start_wayland_portal(spec, emergency_flag, on_trigger);
        }
        Self::start_x11(display_name?, spec, emergency_flag, on_trigger)
    }

    /// Explicitly starts an X11 global hotkey listener on `display_name`.
    pub fn start_x11(
        display_name: &str,
        spec: LinuxHotkeySpec,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Self> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name)).ok()?;
        let conn = Arc::new(conn);
        let setup = conn.setup();
        let root = setup.roots.get(screen_num)?.root;
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let kb = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
        let keycode = find_keycode_in_mapping(
            min_kc,
            usize::from(kb.keysyms_per_keycode),
            &kb.keysyms,
            spec.x11_keysym,
        )?;

        let lock_masks = expand_x11_lock_masks(spec.x11_mod_bits);
        let mut grabbed_masks = Vec::with_capacity(4);
        for (idx, mask_bits) in lock_masks.into_iter().enumerate() {
            let res = conn
                .grab_key(
                    false,
                    root,
                    ModMask::from(mask_bits),
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .ok()
                .and_then(|c| c.check().ok());
            if res.is_some() {
                grabbed_masks.push(mask_bits);
            } else if idx == 0 {
                // Base combination failed (e.g. BadAccess: another client owns it).
                for m in grabbed_masks {
                    let _ = conn.ungrab_key(keycode, root, ModMask::from(m));
                }
                let _ = conn.flush();
                return None;
            }
        }
        if grabbed_masks.is_empty() {
            return None;
        }

        // Create a tiny InputOnly sentinel window so Drop can wake wait_for_event() cleanly.
        let wake_win = conn.generate_id().ok()?;
        let aux = CreateWindowAux::new();
        if conn
            .create_window(
                0,
                wake_win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &aux,
            )
            .ok()
            .and_then(|c| c.check().ok())
            .is_none()
        {
            for m in grabbed_masks {
                let _ = conn.ungrab_key(keycode, root, ModMask::from(m));
            }
            let _ = conn.flush();
            return None;
        }
        let wake_atom = conn
            .intern_atom(false, b"_CRUNCH_MOUSE_HOTKEY_WAKE")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(1);
        let _ = conn.flush();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let conn_t = Arc::clone(&conn);
        let stop_t = Arc::clone(&stop_flag);
        let handle = thread::Builder::new()
            .name("crunch-mouse-x11-hotkey".into())
            .spawn(move || {
                loop {
                    if stop_t.load(Ordering::Acquire) {
                        break;
                    }
                    match conn_t.wait_for_event() {
                        Ok(X11Event::KeyPress(kp)) => {
                            if kp.detail == keycode
                                && x11_state_matches_modifiers(
                                    u16::from(kp.state),
                                    spec.x11_mod_bits,
                                )
                            {
                                emergency_flag.store(true, Ordering::SeqCst);
                                on_trigger(&spec.trigger_label);
                            }
                        }
                        Ok(X11Event::ClientMessage(cm)) if cm.window == wake_win => {
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                for m in grabbed_masks {
                    let _ = conn_t.ungrab_key(keycode, root, ModMask::from(m));
                }
                let _ = conn_t.destroy_window(wake_win);
                let _ = conn_t.flush();
            })
            .ok();

        if handle.is_none() {
            let _ = conn.destroy_window(wake_win);
            for m in expand_x11_lock_masks(spec.x11_mod_bits) {
                let _ = conn.ungrab_key(keycode, root, ModMask::from(m));
            }
            let _ = conn.flush();
            return None;
        }

        Some(Self {
            registered: true,
            state: HotkeyBackendState::X11 {
                conn,
                wake_win,
                wake_atom,
                stop_flag,
                handle,
            },
        })
    }

    /// Probes whether `org.freedesktop.portal.GlobalShortcuts` is exported on the session D-Bus.
    /// Returns `false` safely in headless or non-portal environments without panicking.
    pub fn is_wayland_global_shortcuts_available() -> bool {
        let Ok(conn) = DbusConnection::session() else {
            return false;
        };
        let Ok(props) = DbusProxy::new(
            &conn,
            PORTAL_BUS,
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
        ) else {
            return false;
        };
        let res: Result<OwnedValue, _> = props.call(
            "Get",
            &(PORTAL_GLOBAL_SHORTCUTS_IFACE, "version"),
        );
        res.is_ok()
    }

    /// Attempts to register a global shortcut via `org.freedesktop.portal.GlobalShortcuts` on Wayland.
    /// Degrades safely to `None` if D-Bus / portal is unavailable or times out.
    pub fn start_wayland_portal(
        spec: LinuxHotkeySpec,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Self> {
        if !Self::is_wayland_global_shortcuts_available() {
            return None;
        }
        let conn = DbusConnection::session().ok()?;
        let portal = DbusProxy::new(
            &conn,
            PORTAL_BUS,
            PORTAL_PATH,
            PORTAL_GLOBAL_SHORTCUTS_IFACE,
        )
        .ok()?;

        // Step 1: CreateSession with race-free predicted request path subscription.
        let req_token = next_portal_token("req");
        let sess_token = next_portal_token("sess");
        let create_rx = subscribe_portal_response(&conn, &req_token)?;
        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(req_token.as_str()));
        create_opts.insert("session_handle_token", Value::from(sess_token.as_str()));

        let _req_path: OwnedObjectPath = portal.call("CreateSession", &(create_opts,)).ok()?;
        let (resp_code, resp_results) = create_rx.recv_timeout(PORTAL_TIMEOUT).ok()?;
        if resp_code != 0 {
            return None;
        }
        let session_str: String = resp_results
            .get("session_handle")
            .and_then(|v| String::try_from(v.clone()).ok())?;
        let session_path = OwnedObjectPath::try_from(session_str.as_str()).ok()?;

        // Step 2: BindShortcuts with race-free predicted request path subscription.
        let bind_token = next_portal_token("bind");
        let Some(bind_rx) = subscribe_portal_response(&conn, &bind_token) else {
            close_portal_session(&conn, &session_path);
            return None;
        };
        let mut shortcut_opts: HashMap<&str, Value<'_>> = HashMap::new();
        shortcut_opts.insert(
            "preferred_trigger",
            Value::from(spec.xdg_preferred_trigger.as_str()),
        );
        let shortcuts: Vec<(&str, HashMap<&str, Value<'_>>)> = vec![(SHORTCUT_ID, shortcut_opts)];

        let mut bind_opts: HashMap<&str, Value<'_>> = HashMap::new();
        bind_opts.insert("handle_token", Value::from(bind_token.as_str()));

        let bind_call: Result<OwnedObjectPath, _> =
            portal.call("BindShortcuts", &(&session_path, shortcuts, "", bind_opts));
        if bind_call.is_err() {
            close_portal_session(&conn, &session_path);
            return None;
        }
        let Ok((bind_code, _)) = bind_rx.recv_timeout(PORTAL_TIMEOUT) else {
            close_portal_session(&conn, &session_path);
            return None;
        };
        if bind_code != 0 {
            close_portal_session(&conn, &session_path);
            return None;
        }

        // Step 3: Subscribe to Activated signals on a dedicated listener thread.
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop_flag);
        let conn_t = conn.clone();
        let expected_session = session_path.clone();
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("crunch-mouse-wayland-hotkey".into())
            .spawn(move || {
                let Ok(sig_proxy) = DbusProxy::new(
                    &conn_t,
                    PORTAL_BUS,
                    PORTAL_PATH,
                    PORTAL_GLOBAL_SHORTCUTS_IFACE,
                ) else {
                    return;
                };
                let Ok(signals) = sig_proxy.receive_signal("Activated") else {
                    return;
                };
                let _ = ready.send(());
                for msg in signals {
                    if stop_t.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok((sess, shortcut_id, _ts, _opts)) =
                        msg.body().deserialize::<(
                            OwnedObjectPath,
                            String,
                            u64,
                            HashMap<String, OwnedValue>,
                        )>()
                    else {
                        continue;
                    };
                    if sess == expected_session && shortcut_id == SHORTCUT_ID {
                        emergency_flag.store(true, Ordering::SeqCst);
                        on_trigger(&spec.trigger_label);
                    }
                }
            })
            .ok();

        if handle.is_none() || listening.recv_timeout(PORTAL_TIMEOUT).is_err() {
            stop_flag.store(true, Ordering::SeqCst);
            close_portal_session(&conn, &session_path);
            let _ = conn.clone().close();
            return None;
        }

        Some(Self {
            registered: true,
            state: HotkeyBackendState::WaylandPortal {
                conn,
                session_path,
                stop_flag,
                handle,
            },
        })
    }
}

impl HotkeyHost for LinuxHotkeyManager {
    fn is_registered(&self) -> bool {
        let listener = match &self.state {
            HotkeyBackendState::X11 { handle, .. }
            | HotkeyBackendState::WaylandPortal { handle, .. } => handle,
        };
        self.registered && listener.as_ref().is_some_and(|h| !h.is_finished())
    }
}

impl Drop for LinuxHotkeyManager {
    fn drop(&mut self) {
        match &mut self.state {
            HotkeyBackendState::X11 {
                conn,
                wake_win,
                wake_atom,
                stop_flag,
                handle,
            } => {
                stop_flag.store(true, Ordering::SeqCst);
                let msg = ClientMessageEvent {
                    response_type: CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: *wake_win,
                    type_: *wake_atom,
                    data: ClientMessageData::from([1u32, 0, 0, 0, 0]),
                };
                let _ = conn.send_event(false, *wake_win, EventMask::NO_EVENT, msg);
                let _ = conn.flush();
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
            HotkeyBackendState::WaylandPortal {
                conn,
                session_path,
                stop_flag,
                handle,
            } => {
                stop_flag.store(true, Ordering::SeqCst);
                close_portal_session(conn, session_path);
                // Closing the connection unblocks the signal iterator thread cleanly.
                let _ = conn.clone().close();
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

fn next_portal_token(prefix: &str) -> String {
    let seq = PORTAL_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("crunch_mouse_{prefix}_{}_{seq}", std::process::id())
}

fn close_portal_session(conn: &DbusConnection, session_path: &OwnedObjectPath) {
    if let Ok(sess) = DbusProxy::new(conn, PORTAL_BUS, session_path.as_str(), PORTAL_SESSION_IFACE)
    {
        let _: Result<(), _> = sess.call("Close", &());
    }
}

fn predicted_request_path(conn: &DbusConnection, token: &str) -> Option<OwnedObjectPath> {
    let unique = conn.unique_name()?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
    .ok()
}

fn subscribe_portal_response(
    conn: &DbusConnection,
    token: &str,
) -> Option<mpsc::Receiver<(u32, HashMap<String, OwnedValue>)>> {
    let path_c = predicted_request_path(conn, token)?;
    let conn_c = conn.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("crunch-mouse-portal-wait".into())
        .spawn(move || {
            let Ok(req) = DbusProxy::new(&conn_c, PORTAL_BUS, path_c.as_str(), PORTAL_REQUEST_IFACE)
            else {
                let _ = ready_tx.send(false);
                return;
            };
            let Ok(mut signals) = req.receive_signal("Response") else {
                let _ = ready_tx.send(false);
                return;
            };
            let _ = ready_tx.send(true);
            let Some(msg) = signals.next() else {
                return;
            };
            if let Ok(parsed) = msg
                .body()
                .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            {
                let _ = tx.send(parsed);
            }
        })
        .ok()?;
    if ready_rx.recv_timeout(PORTAL_TIMEOUT).ok() == Some(true) {
        Some(rx)
    } else {
        None
    }
}
