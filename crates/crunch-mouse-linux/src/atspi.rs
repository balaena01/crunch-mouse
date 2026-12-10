use std::time::Instant;

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ElementAction, EngineState,
    ExecutionOutcome, InputAction, InputBackend, RectI32, SideEffectReport, UiElementNode,
    UiTreeSnapshot, VerificationStatus, WindowInfo,
};
use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

/// AT-SPI2 numeric role ID for password input fields (`ATSPI_ROLE_PASSWORD_TEXT`).
const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
/// AT-SPI2 `COORD_TYPE_SCREEN` constant for `Component::GetExtents`.
const ATSPI_COORD_TYPE_SCREEN: u32 = 0;

type AtSpiRef = (String, OwnedObjectPath);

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
    fn connect_a11y_bus() -> Result<Connection, CoreError> {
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

    fn get_connection_pid(conn: &Connection, bus_name: &str) -> Option<u32> {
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
        let root_proxy = Proxy::new(
            conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
            "org.a11y.atspi.Accessible",
        )
        .map_err(|e| atspi_err(format!("create registry root proxy failed: {e}")))?;

        let apps: Vec<AtSpiRef> = root_proxy
            .call("GetChildren", &())
            .map_err(|e| atspi_err(format!("AT-SPI2 root GetChildren failed: {e}")))?;

        let lower_app = window.app_name.to_ascii_lowercase();
        let lower_title = window.title.to_ascii_lowercase();
        let mut fallback_match: Option<AtSpiRef> = None;

        for (app_bus, app_path) in apps {
            let pid_matches = window.pid != 0
                && Self::get_connection_pid(conn, &app_bus) == Some(window.pid);
            let (app_name, children): (String, Vec<AtSpiRef>) = {
                let Ok(app_proxy) = Proxy::new(
                    conn,
                    app_bus.as_str(),
                    app_path.as_str(),
                    "org.a11y.atspi.Accessible",
                ) else {
                    continue;
                };
                let name = app_proxy.get_property("Name").unwrap_or_default();
                let kids = app_proxy.call("GetChildren", &()).unwrap_or_default();
                (name, kids)
            };
            let name_matches = !lower_app.is_empty()
                && app_name.to_ascii_lowercase().contains(&lower_app);

            if !pid_matches && !name_matches {
                continue;
            }

            for (win_bus, win_path) in children {
                let win_title: String = {
                    let Ok(win_proxy) = Proxy::new(
                        conn,
                        win_bus.as_str(),
                        win_path.as_str(),
                        "org.a11y.atspi.Accessible",
                    ) else {
                        continue;
                    };
                    win_proxy.get_property("Name").unwrap_or_default()
                };
                if !lower_title.is_empty()
                    && win_title.to_ascii_lowercase() == lower_title
                {
                    return Ok((win_bus, win_path));
                }
                if fallback_match.is_none() {
                    fallback_match = Some((win_bus, win_path));
                }
            }
            if pid_matches {
                if let Some(found) = fallback_match {
                    return Ok(found);
                }
                return Ok((app_bus, app_path));
            }
        }

        fallback_match.ok_or_else(|| {
            atspi_err(format!(
                "no AT-SPI2 accessible window matched '{}' (pid={})",
                window.app_name, window.pid
            ))
        })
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
        let root = Self::build_node(
            &conn,
            &bus,
            path.as_str(),
            None,
            0,
            max_depth.clamp(1, 24),
            max_nodes.clamp(1, 1500),
            &mut count,
        );
        Ok(UiTreeSnapshot {
            window_id: window.window_id,
            captured_at_ms: EngineState::now_ms(),
            untrusted_external_data: true,
            element_count: count,
            root,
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
    ) -> UiElementNode {
        *count += 1;
        let element_id = Self::encode_element_id(bus_name, path);
        let acc = Proxy::new(conn, bus_name, path, "org.a11y.atspi.Accessible").ok();

        let name = acc
            .as_ref()
            .and_then(|p| p.get_property::<String>("Name").ok())
            .unwrap_or_default();
        let role_id = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, u32>("GetRole", &()).ok())
            .unwrap_or(0);
        let role_name = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, String>("GetRoleName", &()).ok())
            .unwrap_or_else(|| "unknown".into());
        let is_password = is_password_role(role_id, &role_name);

        let bounding_rect = Proxy::new(conn, bus_name, path, "org.a11y.atspi.Component")
            .ok()
            .and_then(|p| {
                p.call::<_, _, (i32, i32, i32, i32)>("GetExtents", &(ATSPI_COORD_TYPE_SCREEN))
                    .ok()
            })
            .map(|(x, y, w, h)| RectI32::new(x, y, x + w.max(0), y + h.max(0)))
            .unwrap_or_default();

        let interfaces: Vec<String> = acc
            .as_ref()
            .and_then(|p| p.call::<_, _, Vec<String>>("GetInterfaces", &()).ok())
            .unwrap_or_default();
        let mut supported_patterns = Vec::new();
        for iface in &interfaces {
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

        // Never leak plaintext from password fields (FR-029).
        let value = if is_password {
            Some("[REDACTED]".into())
        } else if interfaces.iter().any(|i| i.ends_with(".Text")) {
            Proxy::new(conn, bus_name, path, "org.a11y.atspi.Text")
                .ok()
                .and_then(|p| p.call::<_, _, String>("GetText", &(0i32, 256i32)).ok())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let mut children = Vec::new();
        if depth < max_depth && *count < max_nodes {
            if let Some(ref p) = acc {
                if let Ok(raw_children) = p.call::<_, _, Vec<AtSpiRef>>("GetChildren", &()) {
                    for (cbus, cpath) in raw_children {
                        if *count >= max_nodes {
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
                        ));
                    }
                }
            }
        }

        UiElementNode {
            element_id,
            name,
            control_type: role_name,
            automation_id: path.to_string(),
            class_name: bus_name.to_string(),
            bounding_rect,
            enabled: true,
            offscreen: false,
            value,
            toggle_state: None,
            supported_patterns,
            parent_id,
            children,
        }
    }

    /// Detects whether an AT-SPI2 element ID refers to a password input control (FR-029).
    pub fn is_password_element(element_id: &str) -> bool {
        let Some((bus, path)) = Self::decode_element_id(element_id) else {
            return false;
        };
        let Ok(conn) = Self::connect_a11y_bus() else {
            return false;
        };
        let Ok(acc) = Proxy::new(&conn, bus.as_str(), path.as_str(), "org.a11y.atspi.Accessible")
        else {
            return false;
        };
        let role_id = acc.call::<_, _, u32>("GetRole", &()).unwrap_or(0);
        let role_name = acc
            .call::<_, _, String>("GetRoleName", &())
            .unwrap_or_default();
        is_password_role(role_id, &role_name)
    }

    /// Best-effort scan to detect password fields inside `window` for automatic redaction (FR-029).
    pub fn window_has_password_edit(window: &WindowInfo) -> bool {
        let Ok(tree) = Self::get_ui_tree(window, 6, 128) else {
            return false;
        };
        node_contains_password(&tree.root)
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
    ) -> Result<String, CoreError> {
        match action {
            ElementAction::SetValue { value } => {
                let edit = Proxy::new(conn, bus_name, path, "org.a11y.atspi.EditableText")
                    .map_err(|e| atspi_err(format!("EditableText proxy failed: {e}")))?;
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
                let preferred_idx = pick_action_index(&act, n_actions, action);
                let ok: bool = act
                    .call("DoAction", &(preferred_idx))
                    .map_err(|e| atspi_err(format!("Action::DoAction({preferred_idx}) failed: {e}")))?;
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

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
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
        _window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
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
                Self::invoke_element_action(&conn, &bus, &path, element_action)?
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
            verification: VerificationStatus::Verified { evidence },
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

fn pick_action_index(proxy: &Proxy<'_>, n_actions: i32, action: &ElementAction) -> i32 {
    let wanted: &[&str] = match action {
        ElementAction::Toggle => &["toggle", "click", "press", "activate"],
        ElementAction::Expand => &["expand", "expand or contract", "open", "click"],
        ElementAction::Collapse => &["collapse", "expand or contract", "close", "click"],
        ElementAction::Select => &["select", "activate", "click"],
        _ => &["click", "press", "activate"],
    };
    let count = n_actions.min(16);
    for idx in 0..count {
        if let Ok(name) = proxy.call::<_, _, String>("GetName", &(idx)) {
            let low = name.to_ascii_lowercase();
            if wanted.iter().any(|w| low.contains(w)) {
                return idx;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
