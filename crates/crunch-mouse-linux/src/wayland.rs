//! Read-only Wayland accessibility discovery. No compositor-wide input injection.
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use crunch_mouse_core::{BackendKind, RectI32, WindowId, WindowInfo};
use zbus::blocking::Proxy;
use zbus::zvariant::OwnedObjectPath;

use crate::atspi::AtSpi2Backend;
use crate::procfs::{get_process_name, get_process_start_time_100ns, is_process_elevated};

type Accessible = (String, OwnedObjectPath);
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const WAYLAND_MARKER: u64 = 1 << 63;

/// Separate bounded worker pool for Wayland deadline-bounded window discovery, isolated from
/// `atspi::ACTIVE_ATSPI_DEADLINE_THREADS` so a stalled Wayland discovery call cannot exhaust
/// AT-SPI2 UI-tree poll slots (and vice versa). Same residual limitation as `atspi.rs`:
/// post-connect D-Bus RPCs recover automatically via `ConnectionBuilder::method_timeout`,
/// while an indefinitely wedged `Builder::build()` socket handshake caps leaked threads at 4
/// until the socket unblocks/closes or the process restarts.
const MAX_ACTIVE_WAYLAND_DEADLINE_THREADS: usize = 4;

static ACTIVE_WAYLAND_DEADLINE_THREADS: AtomicUsize = AtomicUsize::new(0);

struct WaylandDeadlineThreadSlot;

impl WaylandDeadlineThreadSlot {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_WAYLAND_DEADLINE_THREADS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_ACTIVE_WAYLAND_DEADLINE_THREADS {
                return None;
            }
            match ACTIVE_WAYLAND_DEADLINE_THREADS.compare_exchange(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for WaylandDeadlineThreadSlot {
    fn drop(&mut self) {
        ACTIVE_WAYLAND_DEADLINE_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn deadline_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|dl| Instant::now() >= dl)
}

pub(crate) fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

pub(crate) fn is_accessible_window(id: WindowId) -> bool {
    id.native_id() & WAYLAND_MARKER != 0
}

pub(crate) fn accessible_id(bus: &str, path: &str, pid: u32, start: u64) -> WindowId {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (bus, path).hash(&mut h);
    WindowId::from_native(WAYLAND_MARKER | h.finish(), pid, start)
}

pub(crate) fn list_accessible_windows(
    filter: Option<WindowId>,
    excluded: &HashSet<u64>,
    owner: &dyn Fn(WindowId) -> Option<String>,
) -> Vec<WindowInfo> {
    let mut windows = list_accessible_windows_inner(filter, excluded, None);
    for w in &mut windows {
        w.owner_agent = owner(w.window_id);
    }
    windows
}

/// Deadline-bounded Wayland AT-SPI2 window discovery for `wait_until` window resolution.
///
/// Uses `AtSpi2Backend::connect_a11y_bus_with_deadline` (`method_timeout`), per-RPC deadline
/// checks, and an isolated bounded worker thread with `mpsc::Receiver::recv_timeout(remaining)`
/// so callers always return by `deadline`.
pub(crate) fn list_accessible_windows_with_deadline(
    filter: Option<WindowId>,
    excluded: &HashSet<u64>,
    owner: &dyn Fn(WindowId) -> Option<String>,
    deadline: Instant,
) -> Vec<WindowInfo> {
    if !wayland_session() || deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Vec::new();
    }
    let Some(slot) = WaylandDeadlineThreadSlot::try_acquire() else {
        return Vec::new();
    };
    let excluded_owned = excluded.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawn_res = thread::Builder::new()
        .name("wayland-deadline-resolve".into())
        .spawn(move || {
            let _slot = slot;
            let res = list_accessible_windows_inner(filter, &excluded_owned, Some(deadline));
            let _ = tx.send(res);
        });
    if spawn_res.is_err() {
        return Vec::new();
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Vec::new();
    }
    let Ok(mut windows) = rx.recv_timeout(rem) else {
        return Vec::new();
    };
    for w in &mut windows {
        w.owner_agent = owner(w.window_id);
    }
    windows
}

fn list_accessible_windows_inner(
    filter: Option<WindowId>,
    excluded: &HashSet<u64>,
    deadline: Option<Instant>,
) -> Vec<WindowInfo> {
    if !wayland_session() || deadline_expired(deadline) {
        return Vec::new();
    }
    let Ok(conn) = (match deadline {
        Some(dl) => AtSpi2Backend::connect_a11y_bus_with_deadline(dl),
        None => AtSpi2Backend::connect_a11y_bus(),
    }) else {
        return Vec::new();
    };
    if deadline_expired(deadline) {
        return Vec::new();
    }
    let Ok(root) = Proxy::new(
        &conn,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        ACCESSIBLE,
    ) else {
        return Vec::new();
    };
    let apps: Vec<Accessible> = root.call("GetChildren", &()).unwrap_or_default();
    if deadline_expired(deadline) {
        return Vec::new();
    }
    let mut result = Vec::new();
    for (bus, path) in apps.into_iter().take(256) {
        if deadline_expired(deadline) {
            return Vec::new();
        }
        if !bus.starts_with(':') {
            continue;
        }
        let Some(pid) = AtSpi2Backend::get_connection_pid(&conn, &bus) else {
            if deadline_expired(deadline) {
                return Vec::new();
            }
            continue;
        };
        if deadline_expired(deadline) {
            return Vec::new();
        }
        if pid == 0 || filter.is_some_and(|id| id.pid != pid) {
            continue;
        }
        let start = get_process_start_time_100ns(pid);
        if start == 0 {
            continue;
        }
        let Ok(app) = Proxy::new(&conn, bus.as_str(), path.as_str(), ACCESSIBLE) else {
            continue;
        };
        if deadline_expired(deadline) {
            return Vec::new();
        }
        let children: Vec<Accessible> = app.call("GetChildren", &()).unwrap_or_default();
        if deadline_expired(deadline) {
            return Vec::new();
        }
        for (child_bus, child_path) in children.into_iter().take(128) {
            if deadline_expired(deadline) {
                return Vec::new();
            }
            if child_bus != bus {
                continue;
            }
            let id = accessible_id(&bus, child_path.as_str(), pid, start);
            if excluded.contains(&id.native_id()) || filter.is_some_and(|f| f != id) {
                continue;
            }
            let Ok(win) = Proxy::new(&conn, bus.as_str(), child_path.as_str(), ACCESSIBLE) else {
                continue;
            };
            if deadline_expired(deadline) {
                return Vec::new();
            }
            let title: String = win.get_property("Name").unwrap_or_default();
            if deadline_expired(deadline) {
                return Vec::new();
            }
            if title.trim().is_empty() {
                continue;
            }
            let role: String = win.call("GetRoleName", &()).unwrap_or_default();
            if deadline_expired(deadline) {
                return Vec::new();
            }
            if !matches!(role.as_str(), "frame" | "window" | "dialog" | "alert") {
                continue;
            }
            // AT-SPI under Wayland can withhold global geometry. Never invent a desktop origin.
            result.push(WindowInfo {
                window_id: id,
                canonical_id: id.canonical_with_prefix("way"),
                hwnd: id.native_id(),
                pid,
                process_start_time_100ns: start,
                app_name: get_process_name(pid),
                title,
                class_name: role,
                window_rect: RectI32::default(),
                client_rect: RectI32::default(),
                dpi: 96,
                visible: true,
                minimized: false,
                owner_agent: None,
                available_backends: vec![BackendKind::AtSpi2],
                is_elevated: is_process_elevated(pid),
            });
        }
    }
    result
}

#[test]
fn wayland_identity_is_scoped_to_bus_path_and_process() {
    let id = accessible_id(":1.5", "/frame/1", 7, 99);
    assert!(is_accessible_window(id));
    assert!(!is_accessible_window(WindowId::new(u32::MAX.into(), 7, 99)));
    assert_eq!(
        id.canonical_with_prefix("way").parse::<WindowId>().unwrap(),
        id
    );
    assert_ne!(id, accessible_id(":1.5", "/frame/2", 7, 99));
    assert_ne!(id, accessible_id(":1.6", "/frame/1", 7, 99));
    assert_ne!(id, accessible_id(":1.5", "/frame/1", 7, 100));
}
