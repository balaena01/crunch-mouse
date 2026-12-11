#![cfg(target_os = "macos")]

use std::ptr;
use std::time::Instant;

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ElementAction, EngineState,
    ExecutionOutcome, InputAction, InputBackend, RectI32, SideEffectReport, UiElementNode,
    UiTreeSnapshot, VerificationStatus, WindowInfo,
};

use crate::ffi::{
    cf_string, cf_string_to_rust, AXIsProcessTrusted, AXUIElementCopyActionNames,
    AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementGetTypeID,
    AXUIElementPerformAction, AXUIElementRef, AXUIElementSetAttributeValue, AXValueGetTypeID,
    AXValueGetValue, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef,
    CFBooleanGetTypeID, CFBooleanGetValue, CFGetTypeID, CFTypeRef, CGPoint, CGSize, CfOwned,
    K_AX_ERROR_SUCCESS, K_AX_VALUE_TYPE_CGPOINT, K_AX_VALUE_TYPE_CGSIZE,
};
use crate::model::{decode_ax_element_id, encode_ax_element_id, is_macos_password_role};

fn macax_err(msg: impl Into<String>) -> CoreError {
    CoreError::BackendExecutionFailed {
        backend: "mac_ax".into(),
        message: msg.into(),
    }
}

fn require_accessibility_trusted() -> Result<(), CoreError> {
    if unsafe { AXIsProcessTrusted() != 0 } {
        Ok(())
    } else {
        Err(CoreError::PermissionDenied {
            agent_id: "system".into(),
            operation: "ax_ui_element".into(),
            reason: "macOS Accessibility permission is not granted (AXIsProcessTrusted=false). Grant access in System Settings -> Privacy & Security -> Accessibility.".into(),
        })
    }
}

fn copy_ax_attr(el: AXUIElementRef, attr: &str) -> Option<CfOwned> {
    let key = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, key.as_ptr(), &mut out) };
    if err == K_AX_ERROR_SUCCESS {
        CfOwned::from_owned(out)
    } else {
        None
    }
}

fn copy_ax_string(el: AXUIElementRef, attr: &str) -> Option<String> {
    let val = copy_ax_attr(el, attr)?;
    cf_string_to_rust(val.as_ptr())
}

fn copy_ax_bool(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let val = copy_ax_attr(el, attr)?;
    unsafe {
        if CFGetTypeID(val.as_ptr()) == CFBooleanGetTypeID() {
            Some(CFBooleanGetValue(val.as_ptr()) != 0)
        } else {
            None
        }
    }
}

fn copy_ax_bounds(el: AXUIElementRef) -> RectI32 {
    let ax_val_tid = unsafe { AXValueGetTypeID() };
    let pos = copy_ax_attr(el, "AXPosition").and_then(|v| unsafe {
        if CFGetTypeID(v.as_ptr()) != ax_val_tid {
            return None;
        }
        let mut pt = CGPoint::default();
        if AXValueGetValue(
            v.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&mut pt as *mut CGPoint).cast(),
        ) != 0
        {
            Some(pt)
        } else {
            None
        }
    });
    let size = copy_ax_attr(el, "AXSize").and_then(|v| unsafe {
        if CFGetTypeID(v.as_ptr()) != ax_val_tid {
            return None;
        }
        let mut sz = CGSize::default();
        if AXValueGetValue(
            v.as_ptr(),
            K_AX_VALUE_TYPE_CGSIZE,
            (&mut sz as *mut CGSize).cast(),
        ) != 0
        {
            Some(sz)
        } else {
            None
        }
    });
    match (pos, size) {
        (Some(p), Some(s)) => {
            let l = p.x.round() as i32;
            let t = p.y.round() as i32;
            let w = s.width.round().max(0.0) as i32;
            let h = s.height.round().max(0.0) as i32;
            RectI32::new(l, t, l + w, t + h)
        }
        _ => RectI32::default(),
    }
}

fn copy_ax_actions(el: AXUIElementRef) -> Vec<String> {
    let mut arr_ptr: CFArrayRef = ptr::null();
    let err = unsafe { AXUIElementCopyActionNames(el, &mut arr_ptr) };
    if err != K_AX_ERROR_SUCCESS {
        return Vec::new();
    }
    let Some(arr) = CfOwned::from_owned(arr_ptr) else {
        return Vec::new();
    };
    let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
    if count <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), i) };
        if let Some(s) = cf_string_to_rust(item) {
            out.push(s);
        }
    }
    out
}

/// Non-interfering macOS Accessibility (`AXUIElement`) backend (`BackendKind::MacAx`).
///
/// Never uses `CGEventPost` or `CGEventPostToPid` in `STRICT_ISOLATED` mode.
#[derive(Debug, Default, Clone)]
pub struct MacAxBackend;

impl MacAxBackend {
    pub fn new() -> Self {
        Self
    }

    pub fn is_trusted() -> bool {
        unsafe { AXIsProcessTrusted() != 0 }
    }

    fn find_window_element(window: &WindowInfo) -> Result<(CfOwned, usize), CoreError> {
        require_accessibility_trusted()?;
        let pid = i32::try_from(window.pid)
            .map_err(|_| macax_err("invalid PID for AXUIElementCreateApplication"))?;
        let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid) })
            .ok_or_else(|| macax_err(format!("AXUIElementCreateApplication({pid}) returned null")))?;

        let Some(windows_arr) = copy_ax_attr(app.as_ptr(), "AXWindows") else {
            return Ok((app, 0));
        };
        if unsafe { CFGetTypeID(windows_arr.as_ptr()) != CFArrayGetTypeID() } {
            return Ok((app, 0));
        }
        let count = unsafe { CFArrayGetCount(windows_arr.as_ptr()) };
        let ax_tid = unsafe { AXUIElementGetTypeID() };
        let wanted_title = window.title.to_ascii_lowercase();
        let mut chosen_idx = 0usize;

        for idx in 0..count {
            let item = unsafe { CFArrayGetValueAtIndex(windows_arr.as_ptr(), idx) };
            if item.is_null() || unsafe { CFGetTypeID(item) != ax_tid } {
                continue;
            }
            let title = copy_ax_string(item, "AXTitle").unwrap_or_default();
            if !wanted_title.is_empty() && title.to_ascii_lowercase() == wanted_title {
                chosen_idx = idx as usize;
                break;
            }
        }
        Ok((app, chosen_idx))
    }

    /// Captures a structured `AXUIElement` tree for `window` without stealing focus (FR-011).
    pub fn get_ui_tree(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let (app, win_idx) = Self::find_window_element(window)?;
        let max_depth = max_depth.clamp(1, 24);
        let max_nodes = max_nodes.clamp(1, 1500);
        let mut count = 0usize;

        let root = if let Some(windows_arr) = copy_ax_attr(app.as_ptr(), "AXWindows") {
            let is_arr = unsafe { CFGetTypeID(windows_arr.as_ptr()) == CFArrayGetTypeID() };
            let arr_len = if is_arr {
                unsafe { CFArrayGetCount(windows_arr.as_ptr()) }
            } else {
                0
            };
            if arr_len > 0 && (win_idx as isize) < arr_len {
                let win_ref = unsafe { CFArrayGetValueAtIndex(windows_arr.as_ptr(), win_idx as isize) };
                let mut path = vec![win_idx];
                Self::build_node(
                    window.pid,
                    win_ref,
                    &mut path,
                    None,
                    0,
                    max_depth,
                    max_nodes,
                    &mut count,
                )
            } else {
                let mut path = Vec::new();
                Self::build_node(
                    window.pid,
                    app.as_ptr(),
                    &mut path,
                    None,
                    0,
                    max_depth,
                    max_nodes,
                    &mut count,
                )
            }
        } else {
            let mut path = Vec::new();
            Self::build_node(
                window.pid,
                app.as_ptr(),
                &mut path,
                None,
                0,
                max_depth,
                max_nodes,
                &mut count,
            )
        };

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
        pid: u32,
        el: AXUIElementRef,
        path: &mut Vec<usize>,
        parent_id: Option<String>,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        count: &mut usize,
    ) -> UiElementNode {
        *count += 1;
        let element_id = encode_ax_element_id(pid, path);
        let role = copy_ax_string(el, "AXRole").unwrap_or_else(|| "AXUnknown".into());
        let subrole = copy_ax_string(el, "AXSubrole");
        let is_password = is_macos_password_role(&role, subrole.as_deref());
        let name = copy_ax_string(el, "AXTitle")
            .filter(|s| !s.is_empty())
            .or_else(|| copy_ax_string(el, "AXDescription"))
            .unwrap_or_default();
        let automation_id = copy_ax_string(el, "AXIdentifier").unwrap_or_default();
        let enabled = copy_ax_bool(el, "AXEnabled").unwrap_or(true);
        let bounding_rect = copy_ax_bounds(el);
        let supported_patterns = copy_ax_actions(el);

        // Protect AXSecureTextField plaintext (FR-029).
        let value = if is_password {
            Some("[REDACTED]".into())
        } else {
            copy_ax_string(el, "AXValue").filter(|s| !s.is_empty())
        };

        let children = Self::collect_children(
            pid,
            el,
            path,
            &element_id,
            depth,
            max_depth,
            max_nodes,
            count,
        );

        UiElementNode {
            element_id,
            name,
            control_type: role,
            automation_id,
            class_name: subrole.unwrap_or_else(|| "AXUIElement".into()),
            bounding_rect,
            enabled,
            offscreen: false,
            value,
            toggle_state: None,
            supported_patterns,
            parent_id,
            children,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_children(
        pid: u32,
        el: AXUIElementRef,
        path: &mut Vec<usize>,
        parent_element_id: &str,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        count: &mut usize,
    ) -> Vec<UiElementNode> {
        if depth >= max_depth || *count >= max_nodes {
            return Vec::new();
        }
        let Some(child_arr) = copy_ax_attr(el, "AXChildren") else {
            return Vec::new();
        };
        if unsafe { CFGetTypeID(child_arr.as_ptr()) != CFArrayGetTypeID() } {
            return Vec::new();
        }
        let n = unsafe { CFArrayGetCount(child_arr.as_ptr()) };
        let ax_tid = unsafe { AXUIElementGetTypeID() };
        let mut children = Vec::new();
        for idx in 0..n {
            if *count >= max_nodes {
                break;
            }
            let ch = unsafe { CFArrayGetValueAtIndex(child_arr.as_ptr(), idx) };
            if ch.is_null() || unsafe { CFGetTypeID(ch) != ax_tid } {
                continue;
            }
            path.push(idx as usize);
            children.push(Self::build_node(
                pid,
                ch,
                path,
                Some(parent_element_id.to_string()),
                depth + 1,
                max_depth,
                max_nodes,
                count,
            ));
            path.pop();
        }
        children
    }

    /// Walks an `AXUIElement` path starting from `AXUIElementCreateApplication(pid)`
    /// and invokes `f` on the resolved element reference while keeping parent arrays alive.
    fn with_resolved_element<T, F>(
        pid: u32,
        indices: &[usize],
        f: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(AXUIElementRef) -> Result<T, CoreError>,
    {
        require_accessibility_trusted()?;
        let pid_i32 = i32::try_from(pid).map_err(|_| macax_err("invalid PID"))?;
        let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })
            .ok_or_else(|| macax_err("AXUIElementCreateApplication failed"))?;

        // Keep every intermediate CFArray alive until `f` finishes so borrowed element refs remain valid.
        let mut owned_arrays: Vec<CfOwned> = Vec::with_capacity(indices.len());
        let mut current: AXUIElementRef = app.as_ptr();
        let ax_tid = unsafe { AXUIElementGetTypeID() };

        for (depth, &idx) in indices.iter().enumerate() {
            let attr = if depth == 0 { "AXWindows" } else { "AXChildren" };
            let arr = copy_ax_attr(current, attr)
                .ok_or_else(|| macax_err(format!("element missing {attr} at depth {depth}")))?;
            if unsafe { CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() } {
                return Err(macax_err(format!("{attr} is not a CFArray")));
            }
            let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
            if (idx as isize) >= count {
                return Err(macax_err(format!(
                    "AX child index {idx} out of bounds (count={count}) at depth {depth}"
                )));
            }
            let next = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx as isize) };
            if next.is_null() || unsafe { CFGetTypeID(next) != ax_tid } {
                return Err(macax_err("resolved AX child is not an AXUIElement"));
            }
            current = next;
            owned_arrays.push(arr);
        }

        let res = f(current);
        drop(owned_arrays);
        res
    }

    pub fn is_password_element(element_id: &str) -> bool {
        let Some((pid, indices)) = decode_ax_element_id(element_id) else {
            return false;
        };
        Self::with_resolved_element(pid, &indices, |el| {
            let role = copy_ax_string(el, "AXRole").unwrap_or_default();
            let subrole = copy_ax_string(el, "AXSubrole");
            Ok(is_macos_password_role(&role, subrole.as_deref()))
        })
        .unwrap_or(false)
    }

    pub fn window_has_password_edit(window: &WindowInfo) -> bool {
        let Ok(tree) = Self::get_ui_tree(window, 6, 128) else {
            return false;
        };
        node_contains_password(&tree.root)
    }

    pub fn compute_tree_digest(window: &WindowInfo) -> Option<u64> {
        let tree = Self::get_ui_tree(window, 4, 96).ok()?;
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        hash_node(&tree.root, &mut h);
        Some(h)
    }
}

impl InputBackend for MacAxBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::MacAx
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let trusted = Self::is_trusted();
        let notes = if trusted {
            vec![
                "macOS AXUIElement Accessibility granted (non-interfering element actions)".into(),
                "Coordinate-based CGEventPost / CGEventPostToPid is disabled in STRICT_ISOLATED; use AXUIElement, CDP, or AppAdapter".into(),
            ]
        } else {
            vec![
                "macOS Accessibility permission not granted (AXIsProcessTrusted=false); grant access in System Settings -> Privacy & Security -> Accessibility".into(),
            ]
        };
        BackendCapabilities {
            kind: BackendKind::MacAx,
            supported_ops: if trusted {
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
        let evidence = match action {
            InputAction::InvokeElement {
                element_id,
                element_action,
            } => {
                let (pid, indices) = decode_ax_element_id(element_id).ok_or_else(|| {
                    macax_err(format!(
                        "invalid macOS AX element_id '{element_id}' (expected 'macax:<pid>|<path>')"
                    ))
                })?;
                Self::with_resolved_element(pid, &indices, |el| match element_action {
                    ElementAction::SetValue { value } => {
                        let attr = cf_string("AXValue")
                            .ok_or_else(|| macax_err("failed to allocate AXValue CFString"))?;
                        let val_cf = cf_string(value)
                            .ok_or_else(|| macax_err("failed to allocate value CFString"))?;
                        let err = unsafe {
                            AXUIElementSetAttributeValue(el, attr.as_ptr(), val_cf.as_ptr())
                        };
                        if err == K_AX_ERROR_SUCCESS {
                            Ok("macax_set_value".into())
                        } else {
                            Err(macax_err(format!(
                                "AXUIElementSetAttributeValue(AXValue) failed with AXError {err}"
                            )))
                        }
                    }
                    ElementAction::Invoke
                    | ElementAction::Toggle
                    | ElementAction::Expand
                    | ElementAction::Collapse
                    | ElementAction::Select => {
                        let action_name = match element_action {
                            ElementAction::Select => "AXConfirm",
                            _ => "AXPress",
                        };
                        let act_cf = cf_string(action_name)
                            .ok_or_else(|| macax_err("failed to allocate AX action CFString"))?;
                        let err = unsafe { AXUIElementPerformAction(el, act_cf.as_ptr()) };
                        if err == K_AX_ERROR_SUCCESS {
                            Ok(format!("macax_perform:{action_name}"))
                        } else {
                            Err(macax_err(format!(
                                "AXUIElementPerformAction({action_name}) failed with AXError {err}"
                            )))
                        }
                    }
                    ElementAction::Scroll { .. } => Err(macax_err(
                        "AXUIElement does not provide generic pixel scroll; use CDP or AppAdapter",
                    )),
                })?
            }
            _ => {
                return Err(CoreError::NoCompatibleBackend {
                    reason: format!(
                        "macOS STRICT_ISOLATED forbids physical/focus-stealing CGEvent injection for '{}'; use invoke_element (AXUIElement), loopback CDP, or an AppAdapter",
                        action.name()
                    ),
                });
            }
        };

        Ok(ExecutionOutcome {
            backend: BackendKind::MacAx,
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

fn node_contains_password(node: &UiElementNode) -> bool {
    if is_macos_password_role(&node.control_type, Some(&node.class_name)) {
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
