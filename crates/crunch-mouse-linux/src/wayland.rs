//! Read-only Wayland accessibility discovery. No compositor-wide input injection.
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use crunch_mouse_core::{BackendKind, RectI32, WindowId, WindowInfo};
use zbus::blocking::Proxy;
use zbus::zvariant::OwnedObjectPath;

use crate::atspi::AtSpi2Backend;
use crate::procfs::{get_process_name, get_process_start_time_100ns, is_process_elevated};

type Accessible = (String, OwnedObjectPath);
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const WAYLAND_MARKER: u64 = 1 << 63;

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
    if !wayland_session() {
        return Vec::new();
    }
    let Ok(conn) = AtSpi2Backend::connect_a11y_bus() else {
        return Vec::new();
    };
    let Ok(root) = Proxy::new(
        &conn,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        ACCESSIBLE,
    ) else {
        return Vec::new();
    };
    let apps: Vec<Accessible> = root.call("GetChildren", &()).unwrap_or_default();
    let mut result = Vec::new();
    for (bus, path) in apps.into_iter().take(256) {
        if !bus.starts_with(':') {
            continue;
        }
        let Some(pid) = AtSpi2Backend::get_connection_pid(&conn, &bus) else {
            continue;
        };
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
        let children: Vec<Accessible> = app.call("GetChildren", &()).unwrap_or_default();
        for (child_bus, child_path) in children.into_iter().take(128) {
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
            let title: String = win.get_property("Name").unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }
            let role: String = win.call("GetRoleName", &()).unwrap_or_default();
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
                owner_agent: owner(id),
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
