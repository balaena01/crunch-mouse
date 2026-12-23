use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ElementAction, EngineState,
    ExecutionOutcome, FieldProtection, InputAction, InputBackend, RectI32, SideEffectReport,
    UiElementNode, UiTreeSnapshot, VerificationStatus, WindowInfo,
};
use crunch_mouse_runtime::SecureFieldScan;
use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

/// AT-SPI2 numeric role ID for password input fields (`ATSPI_ROLE_PASSWORD_TEXT`).
const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
/// AT-SPI2 `COORD_TYPE_SCREEN` constant for `Component::GetExtents`.
const ATSPI_COORD_TYPE_SCREEN: u32 = 0;
/// Maximum number of concurrent AT-SPI2 UI-tree deadline poll worker threads.
///
/// Pool isolation: kept strictly separate from `wayland::ACTIVE_WAYLAND_DEADLINE_THREADS`
/// so a stalled Wayland window-discovery D-Bus handshake cannot starve AT-SPI2 tree polls.
///
/// Recovery & residual limitation:
/// - For stalled post-connect D-Bus RPCs, `zbus::blocking::connection::Builder::method_timeout`
///   bounds each call to the poll's remaining budget (`<= 1.5s`), so the worker exits cleanly
///   and releases its slot via `Drop` without permanent exhaustion.
/// - `zbus::blocking::connection::Builder` does not expose a socket-connect/SASL handshake
///   timeout, and `crunch-mouse-linux` does not directly depend on `async-io`/`futures-lite`
///   to race/drop async connection futures. If the D-Bus daemon socket wedges indefinitely
///   during `Builder::build()`, up to 4 worker threads remain blocked and subsequent polls
///   fail fast until the socket closes/unblocks or the process restarts. True connect-time
///   cancellation requires either an async `zbus` rewrite with `async-io` timer racing or a
///   killable helper subprocess boundary (deferred beyond S1).
const MAX_ACTIVE_ATSPI_DEADLINE_THREADS: usize = 4;

static ACTIVE_ATSPI_DEADLINE_THREADS: AtomicUsize = AtomicUsize::new(0);

struct AtSpiDeadlineThreadSlot;

impl AtSpiDeadlineThreadSlot {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_ATSPI_DEADLINE_THREADS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_ACTIVE_ATSPI_DEADLINE_THREADS {
                return None;
            }
            match ACTIVE_ATSPI_DEADLINE_THREADS.compare_exchange(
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

impl Drop for AtSpiDeadlineThreadSlot {
    fn drop(&mut self) {
        ACTIVE_ATSPI_DEADLINE_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn remaining_before_deadline(deadline: Instant) -> Result<Duration, CoreError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err(atspi_err("AT-SPI2 poll timed out"))
    } else {
        Ok(rem)
    }
}

fn check_opt_deadline(deadline: Option<Instant>) -> Result<(), CoreError> {
    if let Some(dl) = deadline {
        let _ = remaining_before_deadline(dl)?;
    }
    Ok(())
}

/// Checks whether a `GetText(0, 256)` result is complete against `CharacterCount`.
/// Exact 256-character text (`CharacterCount == 256` and 256 fetched chars) is complete;
/// values `> 256`, `< 0`, missing `CharacterCount`, or length mismatch are incomplete.
fn is_atspi_text_complete(char_count: Option<i32>, fetched_text: Option<&str>) -> bool {
    let Some(cc) = char_count else {
        return false;
    };
    if !(0..=256).contains(&cc) {
        return false;
    }
    let Some(text) = fetched_text else {
        return false;
    };
    text.chars().count() == cc as usize
}

type AtSpiRef = (String, OwnedObjectPath);

/// AT-SPI GetState returns a bit set in 32-bit words. Missing words are not evidence
/// of a disabled control. Distinguish unavailable state from a successful read.
#[derive(PartialEq, Debug)]
struct AccessibleState {
    enabled: bool,
    showing: bool,
    toggle: Option<&'static str>,
}

fn accessible_state(words: &[u32], role: &str) -> Option<AccessibleState> {
    let first = *words.first()?;
    let checked = first & (1 << 4) != 0;
    let defunct = first & (1 << 6) != 0;
    let enabled = first & (1 << 8) != 0;
    let showing = first & (1 << 25) != 0;
    let stale = first & (1 << 27) != 0;
    if defunct || stale {
        return None;
    }
    let toggle = matches!(
        role,
        "check box"
            | "check menu item"
            | "radio button"
            | "radio menu item"
            | "toggle button"
            | "switch"
    )
    .then(|| {
        if words.get(1).is_some_and(|v| v & 1 != 0) {
            "indeterminate"
        } else if checked {
            "on"
        } else {
            "off"
        }
    });
    Some(AccessibleState {
        enabled,
        showing,
        toggle,
    })
}

fn atspi_err(msg: impl Into<String>) -> CoreError {
    CoreError::BackendExecutionFailed {
        backend: "at_spi2".into(),
        message: msg.into(),
    }
}

/// Pure-Rust AT-SPI2 (D-Bus) non-interfering accessibility backend for Linux (FR-005 / FR-011).
///
/// Reads structured UI trees, detects `password text` controls for FR-029 redaction, and
/// executes `Action::DoAction` / `EditableText` operations without moving the physical mouse
/// or stealing foreground focus. Gracefully degrades when D-Bus or `org.a11y.Bus` is absent.
#[derive(Debug, Default, Clone)]
pub struct AtSpi2Backend;

impl AtSpi2Backend {
    pub fn new() -> Self {
        Self
    }

    /// Connects to the AT-SPI2 accessibility bus via `AT_SPI_BUS_ADDRESS` or session D-Bus
    /// `org.a11y.Bus::GetAddress`. Returns a clean error (never panics) when unavailable.
    pub(crate) fn connect_a11y_bus() -> Result<Connection, CoreError> {
        if std::env::var("NO_AT_BRIDGE").ok().as_deref() == Some("1") {
            return Err(atspi_err(
                "AT-SPI2 is disabled in this environment (NO_AT_BRIDGE=1)",
            ));
        }

        if let Ok(addr) = std::env::var("AT_SPI_BUS_ADDRESS") {
            let trimmed = addr.trim();
            if !trimmed.is_empty() {
                return ConnectionBuilder::address(trimmed)
                    .map_err(|e| atspi_err(format!("invalid AT_SPI_BUS_ADDRESS: {e}")))?
                    .build()
                    .map_err(|e| atspi_err(format!("connect AT_SPI_BUS_ADDRESS failed: {e}")));
            }
        }

        let session = Connection::session()
            .map_err(|e| atspi_err(format!("session D-Bus unavailable: {e}")))?;
        let bus_proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
            .map_err(|e| atspi_err(format!("create org.a11y.Bus proxy failed: {e}")))?;
        let address: String = bus_proxy
            .call("GetAddress", &())
            .map_err(|e| atspi_err(format!("org.a11y.Bus::GetAddress failed: {e}")))?;
        if address.trim().is_empty() {
            return Err(atspi_err("org.a11y.Bus returned empty accessibility address"));
        }

        ConnectionBuilder::address(address.as_str())
            .map_err(|e| atspi_err(format!("parse accessibility bus address failed: {e}")))?
            .build()
            .map_err(|e| atspi_err(format!("connect accessibility bus failed: {e}")))
    }

    /// Connects to the AT-SPI2 accessibility bus bounded by an absolute `deadline`,
    /// applying recalculated `ConnectionBuilder::method_timeout(remaining)` on both
    /// the session D-Bus lookup and the accessibility bus connection.
    pub(crate) fn connect_a11y_bus_with_deadline(deadline: Instant) -> Result<Connection, CoreError> {
        if std::env::var("NO_AT_BRIDGE").ok().as_deref() == Some("1") {
            return Err(CoreError::NoCompatibleBackend {
                reason: "AT-SPI2 is disabled (NO_AT_BRIDGE=1)".into(),
            });
        }

        let rem = remaining_before_deadline(deadline)?;
        if let Ok(addr) = std::env::var("AT_SPI_BUS_ADDRESS") {
            let trimmed = addr.trim();
            if !trimmed.is_empty() {
                return ConnectionBuilder::address(trimmed)
                    .map_err(|e| atspi_err(format!("invalid AT_SPI_BUS_ADDRESS: {e}")))?
                    .method_timeout(rem)
                    .build()
                    .map_err(|e| atspi_err(format!("connect AT_SPI_BUS_ADDRESS failed: {e}")));
            }
        }

        let session = ConnectionBuilder::session()
            .map_err(|e| atspi_err(format!("session D-Bus builder unavailable: {e}")))?
            .method_timeout(rem)
            .build()
            .map_err(|e| atspi_err(format!("session D-Bus unavailable: {e}")))?;
        let _ = remaining_before_deadline(deadline)?;
        let bus_proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
            .map_err(|e| atspi_err(format!("create org.a11y.Bus proxy failed: {e}")))?;
        let address: String = bus_proxy
            .call("GetAddress", &())
            .map_err(|e| atspi_err(format!("org.a11y.Bus::GetAddress failed: {e}")))?;
        if address.trim().is_empty() {
            return Err(atspi_err("org.a11y.Bus returned empty accessibility address"));
        }

        let rem = remaining_before_deadline(deadline)?;
        ConnectionBuilder::address(address.as_str())
            .map_err(|e| atspi_err(format!("parse accessibility bus address failed: {e}")))?
            .method_timeout(rem)
            .build()
            .map_err(|e| atspi_err(format!("connect accessibility bus failed: {e}")))
    }

    /// Checks whether an AT-SPI2 accessibility bus is currently reachable.
    pub fn is_available() -> bool {
        Self::connect_a11y_bus().is_ok()
    }

    /// Encodes `(bus_name, object_path)` into a reversible element ID (`atspi:<bus>|<path>`).
    pub fn encode_element_id(bus_name: &str, path: &str) -> String {
        format!("atspi:{bus_name}|{path}")
    }

    /// Decodes an `atspi:<bus>|<path>` element ID.
    pub fn decode_element_id(element_id: &str) -> Option<(String, String)> {
        let rest = element_id.strip_prefix("atspi:")?;
        let (bus, path) = rest.split_once('|')?;
        if bus.is_empty() || !path.starts_with('/') {
            return None;
        }
        Some((bus.to_string(), path.to_string()))
    }

    pub(crate) fn get_connection_pid(conn: &Connection, bus_name: &str) -> Option<u32> {
        let proxy = Proxy::new(
            conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .ok()?;
        proxy.call::<_, _, u32>("GetConnectionUnixProcessID", &(bus_name)).ok()
    }

    fn find_window_root(conn: &Connection, window: &WindowInfo) -> Result<AtSpiRef, CoreError> {
        Self::find_window_root_with_deadline(conn, window, None)
    }

    fn find_window_root_with_deadline(
        conn: &Connection,
        window: &WindowInfo,
        deadline: Option<Instant>,
    ) -> Result<AtSpiRef, CoreError> {
        check_opt_deadline(deadline)?;
        let root_proxy = Proxy::new(
            conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
            "org.a11y.atspi.Accessible",
        )
        .map_err(|e| atspi_err(format!("create registry root proxy failed: {e}")))?;

        check_opt_deadline(deadline)?;
        let apps: Vec<AtSpiRef> = root_proxy
            .call("GetChildren", &())
            .map_err(|e| atspi_err(format!("AT-SPI2 root GetChildren failed: {e}")))?;

        if window.pid == 0 || window.title.trim().is_empty() {
            return Err(CoreError::TargetMismatch);
        }
        let mut found = None;
        for (bus, path) in apps {
            check_opt_deadline(deadline)?;
            if !bus.starts_with(':') {
                continue;
            }
            let pid = Self::get_connection_pid(conn, &bus);
            check_opt_deadline(deadline)?;
            if pid != Some(window.pid) {
                continue;
            }
            let app = Proxy::new(
                conn,
                bus.as_str(),
                path.as_str(),
                "org.a11y.atspi.Accessible",
            )
            .map_err(|_| CoreError::TargetMismatch)?;
            check_opt_deadline(deadline)?;
            let children: Vec<AtSpiRef> = app.call("GetChildren", &()).map_err(|_| {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    atspi_err("AT-SPI2 poll timed out")
                } else {
                    CoreError::TargetMismatch
                }
            })?;
            for (child_bus, child_path) in children {
                check_opt_deadline(deadline)?;
                if child_bus != bus {
                    continue;
                }
                if crate::wayland::is_accessible_window(window.window_id)
                    && crate::wayland::accessible_id(
                        &child_bus,
                        child_path.as_str(),
                        window.pid,
                        window.process_start_time_100ns,
                    ) != window.window_id
                {
                    continue;
                }
                check_opt_deadline(deadline)?;
                let title: String = Proxy::new(
                    conn,
                    child_bus.as_str(),
                    child_path.as_str(),
                    "org.a11y.atspi.Accessible",
                )
                .and_then(|p| p.get_property("Name"))
                .map_err(|_| {
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        atspi_err("AT-SPI2 poll timed out")
                    } else {
                        CoreError::TargetMismatch
                    }
                })?;
                if title == window.title && found.replace((child_bus, child_path)).is_some() {
                    return Err(CoreError::TargetMismatch);
                }
            }
        }
        check_opt_deadline(deadline)?;
        found.ok_or(CoreError::TargetMismatch)
    }

    fn validate_element(
        conn: &Connection,
        window: &WindowInfo,
        bus: &str,
        path: &str,
    ) -> Result<(), CoreError> {
        let (root_bus, root_path) = Self::find_window_root(conn, window)?;
        if root_bus != bus {
            return Err(CoreError::TargetMismatch);
        }
        let mut current = path.to_string();
        for _ in 0..=24 {
            if current == root_path.as_str() {
                return Ok(());
            }
            let (owner, parent): AtSpiRef =
                Proxy::new(conn, bus, current.as_str(), "org.a11y.atspi.Accessible")
                    .and_then(|p| p.get_property("Parent"))
                    .map_err(|_| CoreError::TargetMismatch)?;
            if owner != root_bus || parent.as_str() == current {
                break;
            }
            current = parent.to_string();
        }
        Err(CoreError::TargetMismatch)
    }

    /// Captures a structured AT-SPI2 accessibility tree for `window` without stealing focus.
    pub fn get_ui_tree(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let conn = Self::connect_a11y_bus()?;
        let (bus, path) = Self::find_window_root(&conn, window)?;
        let mut count = 0usize;
        let mut complete = true;
        let root = Self::build_node(
            &conn,
            &bus,
            path.as_str(),
            None,
            0,
            max_depth.clamp(1, 24),
            max_nodes.clamp(1, 1500),
            &mut count,
            &mut complete,
            None,
        )?;
        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
            complete,
        })
    }

    /// Captures a structured AT-SPI2 accessibility tree strictly bounded by an absolute `deadline`.
    ///
    /// Combines `zbus::blocking::connection::Builder::method_timeout(remaining)` on both D-Bus
    /// connections, per-RPC deadline checks inside traversal, and a bounded worker thread
    /// (`MAX_ACTIVE_ATSPI_DEADLINE_THREADS`) with `mpsc::Receiver::recv_timeout(remaining)` so
    /// the caller always returns by `deadline` even if an individual RPC or socket handshake stalls.
    pub fn get_ui_tree_with_deadline(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let _ = remaining_before_deadline(deadline)?;
        if std::env::var("NO_AT_BRIDGE").ok().as_deref() == Some("1") {
            return Err(CoreError::NoCompatibleBackend {
                reason: "AT-SPI2 is disabled (NO_AT_BRIDGE=1)".into(),
            });
        }
        let Some(slot) = AtSpiDeadlineThreadSlot::try_acquire() else {
            return Err(atspi_err(
                "AT-SPI2 poll worker limit reached due to prior stalled D-Bus call",
            ));
        };
        let window_owned = window.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let spawn_res = thread::Builder::new()
            .name("atspi-deadline-poll".into())
            .spawn(move || {
                let _slot = slot;
                let res = Self::get_ui_tree_with_deadline_inner(
                    &window_owned,
                    max_depth,
                    max_nodes,
                    deadline,
                );
                let _ = tx.send(res);
            });
        if let Err(e) = spawn_res {
            return Err(atspi_err(format!(
                "failed to spawn AT-SPI2 deadline poll thread: {e}"
            )));
        }
        let rem = remaining_before_deadline(deadline)?;
        match rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(atspi_err("AT-SPI2 poll timed out")),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(atspi_err("AT-SPI2 poll worker terminated unexpectedly"))
            }
        }
    }

    fn get_ui_tree_with_deadline_inner(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let conn = Self::connect_a11y_bus_with_deadline(deadline)?;
        let (bus, path) = Self::find_window_root_with_deadline(&conn, window, Some(deadline))?;
        let mut count = 0usize;
        let mut complete = true;
        let root = Self::build_node(
            &conn,
            &bus,
            path.as_str(),
            None,
            0,
            max_depth.clamp(1, 24),
            max_nodes.clamp(1, 1500),
            &mut count,
            &mut complete,
            Some(deadline),
        )?;
        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
            complete,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        conn: &Connection,
        bus_name: &str,
        path: &str,
        parent_id: Option<String>,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        count: &mut usize,
        complete: &mut bool,
        deadline: Option<Instant>,
    ) -> Result<UiElementNode, CoreError> {
        check_opt_deadline(deadline)?;
        *count += 1;
        let element_id = Self::encode_element_id(bus_name, path);
        let acc = Proxy::new(conn, bus_name, path, "org.a11y.atspi.Accessible").ok();
        if acc.is_none() {
            *complete = false;
        }

        check_opt_deadline(deadline)?;
        let name = match acc
            .as_ref()
            .and_then(|p| p.get_property::<String>("Name").ok())
        {
            Some(n) => n,
            None => {
                check_opt_deadline(deadline)?;
                *complete = false;
                String::new()
            }
        };
        check_opt_deadline(deadline)?;
        let role_id_opt = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, u32>("GetRole", &()).ok());
        if role_id_opt.is_none() {
            check_opt_deadline(deadline)?;
        }
        check_opt_deadline(deadline)?;
        let role_name_opt = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, String>("GetRoleName", &()).ok());
        if role_name_opt.is_none() {
            check_opt_deadline(deadline)?;
        }
        let protection = classify_atspi_protection(role_id_opt, role_name_opt.as_deref());
        if protection == FieldProtection::Unknown {
            *complete = false;
        }
        let role_name = role_name_opt.unwrap_or_else(|| "unknown".into());
        check_opt_deadline(deadline)?;
        let state = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, Vec<u32>>("GetState", &()).ok())
            .and_then(|words| accessible_state(&words, &role_name));
        if state.is_none() {
            check_opt_deadline(deadline)?;
        }

        check_opt_deadline(deadline)?;
        let bounding_rect = Proxy::new(conn, bus_name, path, "org.a11y.atspi.Component")
            .ok()
            .and_then(|p| {
                p.call::<_, _, (i32, i32, i32, i32)>("GetExtents", &(ATSPI_COORD_TYPE_SCREEN))
                    .ok()
            })
            .map(|(x, y, w, h)| {
                RectI32::new(x, y, x.saturating_add(w.max(0)), y.saturating_add(h.max(0)))
            })
            .unwrap_or_default();

        check_opt_deadline(deadline)?;
        let interfaces_res: Option<Vec<String>> = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, Vec<String>>("GetInterfaces", &()).ok());
        if interfaces_res.is_none() {
            check_opt_deadline(deadline)?;
            *complete = false;
        }
        let mut supported_patterns = Vec::new();
        if state.is_none() {
            supported_patterns.push("StateUnavailable".into());
        }
        if let Some(ref interfaces) = interfaces_res {
            for iface in interfaces {
                if iface.ends_with(".Action") {
                    supported_patterns.push("Invoke".into());
                } else if iface.ends_with(".EditableText") {
                    supported_patterns.push("Value".into());
                } else if iface.ends_with(".Value") {
                    supported_patterns.push("RangeValue".into());
                } else if iface.ends_with(".Selection") {
                    supported_patterns.push("Selection".into());
                }
            }
        }

        // Never leak plaintext from password fields (FR-029).
        let value = if protection == FieldProtection::Protected {
            Some("[REDACTED]".into())
        } else if protection != FieldProtection::Public {
            None
        } else if interfaces_res
            .as_ref()
            .is_some_and(|ifaces| ifaces.iter().any(|i| i.ends_with(".Text")))
        {
            check_opt_deadline(deadline)?;
            match Proxy::new(conn, bus_name, path, "org.a11y.atspi.Text") {
                Ok(text_proxy) => {
                    check_opt_deadline(deadline)?;
                    let char_count = text_proxy.get_property::<i32>("CharacterCount").ok();
                    if char_count.is_none() {
                        check_opt_deadline(deadline)?;
                    }
                    check_opt_deadline(deadline)?;
                    match text_proxy.call::<_, _, String>("GetText", &(0i32, 256i32)) {
                        Ok(s) => {
                            if !is_atspi_text_complete(char_count, Some(s.as_str())) {
                                *complete = false;
                            }
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        Err(_) => {
                            check_opt_deadline(deadline)?;
                            *complete = false;
                            None
                        }
                    }
                }
                Err(_) => {
                    *complete = false;
                    None
                }
            }
        } else {
            None
        };

        let mut children = Vec::new();
        check_opt_deadline(deadline)?;
        match acc
            .as_ref()
            .and_then(|p| p.call::<_, _, Vec<AtSpiRef>>("GetChildren", &()).ok())
        {
            None => {
                check_opt_deadline(deadline)?;
                *complete = false;
            }
            Some(raw_children) => {
                if !raw_children.is_empty() && (depth >= max_depth || *count >= max_nodes) {
                    *complete = false;
                } else {
                    for (cbus, cpath) in raw_children {
                        check_opt_deadline(deadline)?;
                        if cbus != bus_name {
                            *complete = false;
                            continue;
                        }
                        if *count >= max_nodes {
                            *complete = false;
                            break;
                        }
                        children.push(Self::build_node(
                            conn,
                            &cbus,
                            cpath.as_str(),
                            Some(element_id.clone()),
                            depth + 1,
                            max_depth,
                            max_nodes,
                            count,
                            complete,
                            deadline,
                        )?);
                    }
                }
            }
        }

        Ok(UiElementNode {
            element_id,
            name,
            control_type: role_name,
            automation_id: path.to_string(),
            class_name: bus_name.to_string(),
            bounding_rect,
            enabled: state.as_ref().is_some_and(|s| s.enabled),
            offscreen: state.as_ref().is_some_and(|s| !s.showing),
            value,
            toggle_state: state.and_then(|s| s.toggle.map(str::to_string)),
            supported_patterns,
            parent_id,
            children,
            protection,
        })
    }

    pub fn element_bounds(window: &WindowInfo, id: &str) -> Result<RectI32, CoreError> {
        let (bus, path) = Self::decode_element_id(id).ok_or(CoreError::TargetMismatch)?;
        let conn = Self::connect_a11y_bus()?;
        Self::validate_element(&conn, window, &bus, &path)?;
        if Self::password_role(&conn, &bus, &path) {
            return Err(CoreError::TargetMismatch);
        }
        let (x, y, w, h): (i32, i32, i32, i32) = Proxy::new(
            &conn,
            bus.as_str(),
            path.as_str(),
            "org.a11y.atspi.Component",
        )
        .and_then(|proxy| proxy.call("GetExtents", &(ATSPI_COORD_TYPE_SCREEN)))
        .map_err(|_| CoreError::TargetMismatch)?;
        let rect = RectI32::new(
            x,
            y,
            x.checked_add(w).ok_or(CoreError::TargetMismatch)?,
            y.checked_add(h).ok_or(CoreError::TargetMismatch)?,
        );
        if rect.is_empty() || window.client_rect.intersect(&rect) != Some(rect) {
            return Err(CoreError::TargetMismatch);
        }
        Ok(rect)
    }

    /// Detects whether an AT-SPI2 element ID refers to a password input control (FR-029).
    pub fn is_password_in_window(window: &WindowInfo, element_id: &str) -> bool {
        let Some((bus, path)) = Self::decode_element_id(element_id) else {
            return true;
        };
        let Ok(conn) = Self::connect_a11y_bus() else {
            return true;
        };
        if Self::validate_element(&conn, window, &bus, &path).is_err() {
            return true;
        }
        Self::password_role(&conn, &bus, &path)
    }

    pub fn is_password_element(element_id: &str) -> bool {
        let Some((bus, path)) = Self::decode_element_id(element_id) else {
            return false;
        };
        let Ok(conn) = Self::connect_a11y_bus() else {
            return false;
        };
        Self::password_role(&conn, &bus, &path)
    }

    fn password_role(conn: &Connection, bus: &str, path: &str) -> bool {
        let Ok(acc) = Proxy::new(conn, bus, path, "org.a11y.atspi.Accessible") else {
            return true;
        };
        let role_id = acc.call::<_, _, u32>("GetRole", &()).unwrap_or(0);
        let role_name = acc
            .call::<_, _, String>("GetRoleName", &())
            .unwrap_or_default();
        role_id == 0 || is_password_role(role_id, &role_name)
    }

    /// Bounding rectangles of every `password text` (`ATSPI_ROLE_PASSWORD_TEXT`) control under
    /// `window`, in desktop screen pixels. Returns `Unsupported` when no AT-SPI2 bus is reachable
    /// (for example headless or `NO_AT_BRIDGE=1`), and fails closed (`Failed`) when a bus is
    /// reachable but the window tree cannot be checked within `budget`.
    pub fn secure_field_regions(window: &WindowInfo, budget: Duration) -> SecureFieldScan {
        let Ok(conn) = Self::connect_a11y_bus() else {
            return SecureFieldScan::Unsupported;
        };
        match Self::scan_secure_fields(&conn, window, Instant::now() + budget) {
            Ok(regions) => SecureFieldScan::Complete {
                source: "atspi_password_text",
                regions,
            },
            Err(reason) => SecureFieldScan::failed(reason),
        }
    }

    fn scan_secure_fields(
        conn: &Connection,
        window: &WindowInfo,
        deadline: Instant,
    ) -> Result<Vec<RectI32>, String> {
        const MAX_NODES: usize = 20_000;
        const MAX_DEPTH: usize = 128;
        if Instant::now() >= deadline {
            return Err("AT-SPI2 scan timed out".into());
        }
        let (root_bus, root_path) = Self::find_window_root(conn, window)
            .map_err(|_| "window not found in AT-SPI2".to_string())?;
        let mut stack: Vec<(String, String, usize)> =
            vec![(root_bus.clone(), root_path.to_string(), 0)];
        let mut visited = 0usize;
        let mut regions = Vec::new();
        while let Some((bus, path, depth)) = stack.pop() {
            visited += 1;
            if visited > MAX_NODES {
                return Err(format!("more than {MAX_NODES} elements"));
            }
            if Instant::now() >= deadline {
                return Err("AT-SPI2 scan timed out".into());
            }
            let acc = Proxy::new(conn, bus.as_str(), path.as_str(), "org.a11y.atspi.Accessible")
                .map_err(|_| "AT-SPI2 accessible proxy failed".to_string())?;
            let role_id: u32 = acc
                .call("GetRole", &())
                .map_err(|_| "element role unreadable".to_string())?;
            let role_name: String = acc
                .call("GetRoleName", &())
                .map_err(|_| "element role name unreadable".to_string())?;
            if is_password_role(role_id, &role_name) {
                let (x, y, w, h): (i32, i32, i32, i32) = Proxy::new(
                    conn,
                    bus.as_str(),
                    path.as_str(),
                    "org.a11y.atspi.Component",
                )
                .and_then(|p| p.call("GetExtents", &(ATSPI_COORD_TYPE_SCREEN)))
                .map_err(|_| "secure field without bounds".to_string())?;
                if w <= 0 || h <= 0 {
                    return Err("secure field without bounds".into());
                }
                let right = x
                    .checked_add(w)
                    .ok_or_else(|| "secure field bounds overflow".to_string())?;
                let bottom = y
                    .checked_add(h)
                    .ok_or_else(|| "secure field bounds overflow".to_string())?;
                regions.push(RectI32::new(x, y, right, bottom));
                continue;
            }
            let raw_children: Vec<AtSpiRef> = acc
                .call("GetChildren", &())
                .map_err(|_| "AT-SPI2 GetChildren failed".to_string())?;
            if !raw_children.is_empty() && depth >= MAX_DEPTH {
                return Err(format!("tree deeper than {MAX_DEPTH}"));
            }
            for (cbus, cpath) in raw_children {
                if cbus != root_bus {
                    continue;
                }
                stack.push((cbus, cpath.to_string(), depth + 1));
            }
        }
        Ok(regions)
    }

    /// Best-effort scan to detect password fields inside `window` for automatic redaction (FR-029).
    pub fn window_has_password_edit(window: &WindowInfo) -> bool {
        let Ok(tree) = Self::get_ui_tree(window, 6, 128) else {
            return true;
        };
        tree.element_count >= 128 || node_contains_password(&tree.root)
    }

    /// Computes a lightweight structural digest of the AT-SPI2 UI tree for post-action verification.
    pub fn compute_tree_digest(window: &WindowInfo) -> Option<u64> {
        let tree = Self::get_ui_tree(window, 4, 96).ok()?;
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        hash_node(&tree.root, &mut h);
        Some(h)
    }

    fn invoke_element_action(
        conn: &Connection,
        bus_name: &str,
        path: &str,
        action: &ElementAction,
        check: &crunch_mouse_core::DispatchCheck<'_>,
    ) -> Result<String, CoreError> {
        match action {
            ElementAction::SetValue { value } => {
                let edit = Proxy::new(conn, bus_name, path, "org.a11y.atspi.EditableText")
                    .map_err(|e| atspi_err(format!("EditableText proxy failed: {e}")))?;
                check()?;
                let ok: bool = edit
                    .call("SetTextContents", &(value.as_str()))
                    .map_err(|e| atspi_err(format!("EditableText::SetTextContents failed: {e}")))?;
                if ok {
                    Ok("atspi_set_text_contents".into())
                } else {
                    Err(atspi_err("EditableText::SetTextContents returned false"))
                }
            }
            ElementAction::Invoke
            | ElementAction::Toggle
            | ElementAction::Expand
            | ElementAction::Collapse
            | ElementAction::Select => {
                let act = Proxy::new(conn, bus_name, path, "org.a11y.atspi.Action")
                    .map_err(|e| atspi_err(format!("Action proxy failed: {e}")))?;
                let n_actions: i32 = act
                    .get_property("NActions")
                    .or_else(|_| act.call::<_, _, i32>("GetNActions", &()))
                    .unwrap_or(1);
                if n_actions <= 0 {
                    return Err(atspi_err("AT-SPI2 element exposes 0 actions"));
                }
                let preferred_idx =
                    pick_action_index(&act, n_actions, action).ok_or(CoreError::TargetMismatch)?;
                check()?;
                let ok: bool = act.call("DoAction", &(preferred_idx)).map_err(|e| {
                    atspi_err(format!("Action::DoAction({preferred_idx}) failed: {e}"))
                })?;
                if ok {
                    Ok(format!("atspi_do_action:{preferred_idx}"))
                } else {
                    Err(atspi_err(format!(
                        "Action::DoAction({preferred_idx}) returned false"
                    )))
                }
            }
            ElementAction::Scroll { .. } => Err(atspi_err(
                "AT-SPI2 does not provide generic pixel scroll; use CDP or VirtualDisplayInput",
            )),
        }
    }
}

impl InputBackend for AtSpi2Backend {
    fn kind(&self) -> BackendKind {
        BackendKind::AtSpi2
    }

    fn supports_action_kind(&self, action: &InputAction) -> bool {
        action.element_backend() == Some(BackendKind::AtSpi2)
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        if crate::wayland::is_accessible_window(_window.window_id) {
            return BackendCapabilities {
                kind: BackendKind::AtSpi2, supported_ops: vec![AllowedOp::ReadUiTree],
                non_interfering: true, supports_unicode_text: false, supports_background_window: true,
                notes: vec!["Wayland tree only. Shared input disabled. / Wayland は要素参照のみ。共有環境への入力は無効です。".into()],
            };
        }
        let available = Self::is_available();
        let mut notes = Vec::new();
        if available {
            notes.push("AT-SPI2 D-Bus accessibility bus reachable (non-interfering)".into());
        } else {
            notes.push(
                "AT-SPI2 accessibility bus unavailable in this session; element actions require an active AT-SPI2 bus".into(),
            );
        }
        BackendCapabilities {
            kind: BackendKind::AtSpi2,
            supported_ops: if available {
                vec![AllowedOp::InvokeElement]
            } else {
                Vec::new()
            },
            non_interfering: true,
            supports_unicode_text: true,
            supports_background_window: true,
            notes,
        }
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_checked(window, action, &|| Ok(()))
    }

    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &crunch_mouse_core::DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        if crate::wayland::is_accessible_window(window.window_id) {
            return Err(CoreError::TargetMismatch);
        }
        let start = Instant::now();
        let conn = Self::connect_a11y_bus()?;
        let evidence = match action {
            InputAction::InvokeElement {
                element_id,
                element_action,
            } => {
                let (bus, path) = Self::decode_element_id(element_id).ok_or_else(|| {
                    atspi_err(format!(
                        "invalid AT-SPI2 element_id '{element_id}' (expected 'atspi:<bus>|<path>')"
                    ))
                })?;
                Self::validate_element(&conn, window, &bus, &path)?;
                let state = Proxy::new(
                    &conn,
                    bus.as_str(),
                    path.as_str(),
                    "org.a11y.atspi.Accessible",
                )
                .and_then(|acc| acc.call::<_, _, Vec<u32>>("GetState", &()))
                .map_err(|_| CoreError::TargetMismatch)?;
                if !accessible_state(&state, "").is_some_and(|s| s.enabled) {
                    return Err(CoreError::TargetMismatch);
                }
                Self::invoke_element_action(&conn, &bus, &path, element_action, check)?
            }
            _ => {
                return Err(CoreError::NoCompatibleBackend {
                    reason: format!(
                        "AT-SPI2 supports semantic invoke_element only; '{}' on a regular Linux desktop requires CDP, AppAdapter, or an isolated virtual display",
                        action.name()
                    ),
                });
            }
        };

        Ok(ExecutionOutcome {
            backend: BackendKind::AtSpi2,
            dispatched: true,
            verification: VerificationStatus::Unverified { reason: evidence },
            side_effects: SideEffectReport {
                moved_physical_cursor: false,
                changed_foreground_window: false,
                modified_clipboard: false,
                dispatched_to_target: true,
                may_have_executed: true,
                focus_warning: None,
            },
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            diff: None,
        })
    }
}

pub fn is_password_role(role_id: u32, role_name: &str) -> bool {
    if role_id == ATSPI_ROLE_PASSWORD_TEXT {
        return true;
    }
    let lower = role_name.to_ascii_lowercase();
    lower == "password text" || lower == "password_text" || lower == "password"
}

/// Classifies protection from AT-SPI2 numeric role ID and role name.
/// When numeric and string roles disagree, `Protected` takes precedence.
pub(crate) fn classify_atspi_protection(
    role_id: Option<u32>,
    role_name: Option<&str>,
) -> FieldProtection {
    let id_is_pw = role_id == Some(ATSPI_ROLE_PASSWORD_TEXT);
    let name_is_pw = role_name.is_some_and(|name| is_password_role(0, name));
    if id_is_pw || name_is_pw {
        return FieldProtection::Protected;
    }
    match (role_id, role_name) {
        (Some(id), Some(name)) if id != 0 && !name.trim().is_empty() => FieldProtection::Public,
        _ => FieldProtection::Unknown,
    }
}

fn node_contains_password(node: &UiElementNode) -> bool {
    if is_password_role(0, &node.control_type) {
        return true;
    }
    node.children.iter().any(node_contains_password)
}

fn hash_node(node: &UiElementNode, h: &mut u64) {
    for b in node
        .element_id
        .bytes()
        .chain(node.name.bytes())
        .chain(node.control_type.bytes())
    {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if let Some(ref v) = node.value {
        for b in v.bytes() {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    for ch in &node.children {
        hash_node(ch, h);
    }
}

fn pick_action_index(proxy: &Proxy<'_>, n_actions: i32, action: &ElementAction) -> Option<i32> {
    let wanted: &[&str] = match action {
        ElementAction::Toggle => &["toggle"],
        ElementAction::Expand => &["expand", "open"],
        ElementAction::Collapse => &["collapse", "close"],
        ElementAction::Select => &["select"],
        _ => &["click", "press", "activate"],
    };
    let count = n_actions.min(16);
    for idx in 0..count {
        if let Ok(name) = proxy.call::<_, _, String>("GetName", &(idx)) {
            let low = name.to_ascii_lowercase();
            if wanted.contains(&low.trim()) {
                return Some(idx);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atspi_state_distinguishes_disabled_unknown_and_mixed() {
        let bits = (1 << 25) | (1 << 8) | (1 << 4);
        assert_eq!(
            accessible_state(&[bits, 0], "check box"),
            Some(AccessibleState {
                enabled: true,
                showing: true,
                toggle: Some("on"),
            })
        );
        assert_eq!(
            accessible_state(&[bits, 1], "toggle button")
                .unwrap()
                .toggle,
            Some("indeterminate")
        );
        assert_eq!(accessible_state(&[0], "text").unwrap().toggle, None);
        assert!(!accessible_state(&[0], "text").unwrap().enabled);
        assert!(accessible_state(&[], "text").is_none());
        assert!(accessible_state(&[bits | 1 << 6], "text").is_none());
    }

    #[test]
    fn atspi_protection_prefers_protected_on_contradictory_roles() {
        assert_eq!(
            classify_atspi_protection(Some(ATSPI_ROLE_PASSWORD_TEXT), Some("text")),
            FieldProtection::Protected
        );
        assert_eq!(
            classify_atspi_protection(Some(12), Some("password text")),
            FieldProtection::Protected
        );
        assert_eq!(
            classify_atspi_protection(Some(0), Some("push button")),
            FieldProtection::Unknown
        );
        assert_eq!(
            classify_atspi_protection(None, Some("push button")),
            FieldProtection::Unknown
        );
        assert_eq!(
            classify_atspi_protection(Some(12), Some("push button")),
            FieldProtection::Public
        );
    }

    #[test]
    fn encodes_and_decodes_atspi_element_ids() {
        let id = AtSpi2Backend::encode_element_id(":1.42", "/org/a11y/atspi/accessible/12");
        assert_eq!(id, "atspi::1.42|/org/a11y/atspi/accessible/12");
        assert_eq!(
            AtSpi2Backend::decode_element_id(&id),
            Some((":1.42".into(), "/org/a11y/atspi/accessible/12".into()))
        );
        assert_eq!(AtSpi2Backend::decode_element_id("uia:0"), None);
        assert_eq!(AtSpi2Backend::decode_element_id("atspi:|/bad"), None);
    }

    #[test]
    fn identifies_atspi_password_roles() {
        assert!(is_password_role(40, "unknown"));
        assert!(is_password_role(0, "password text"));
        assert!(is_password_role(0, "Password Text"));
        assert!(!is_password_role(0, "text"));
    }

    #[test]
    fn atspi_text_completeness_handles_exact_256_char_boundary() {
        let s0 = "";
        let s255 = "a".repeat(255);
        let s256 = "あ".repeat(256);
        assert!(is_atspi_text_complete(Some(0), Some(s0)));
        assert!(is_atspi_text_complete(Some(255), Some(&s255)));
        // Exact 256 characters must be treated as complete (not truncated).
        assert!(is_atspi_text_complete(Some(256), Some(&s256)));
        // >256 characters, missing CharacterCount, negative count, or length mismatch -> incomplete.
        assert!(!is_atspi_text_complete(Some(257), Some(&s256)));
        assert!(!is_atspi_text_complete(Some(256), Some(&s255)));
        assert!(!is_atspi_text_complete(None, Some(&s255)));
        assert!(!is_atspi_text_complete(Some(-1), Some(s0)));
        assert!(!is_atspi_text_complete(Some(10), None));
    }
}
