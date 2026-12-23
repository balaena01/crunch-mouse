#![cfg(target_os = "macos")]

use std::ptr;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ElementAction, EngineState,
    ExecutionOutcome, FieldProtection, InputAction, InputBackend, RectI32, SideEffectReport,
    UiElementNode, UiTreeSnapshot, VerificationStatus, WindowInfo,
};

use crunch_mouse_runtime::SecureFieldScan;

use crate::ffi::{
    cf_string, cf_string_array, cf_string_to_rust, AXError, AXIsProcessTrusted,
    AXUIElementCopyActionNames, AXUIElementCopyAttributeValue,
    AXUIElementCopyMultipleAttributeValues, AXUIElementCreateApplication, AXUIElementGetPid,
    AXUIElementGetTypeID, AXUIElementIsAttributeSettable, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, AXValueGetTypeID,
    AXValueGetValue, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef,
    CFBooleanGetTypeID, CFBooleanGetValue, CFGetTypeID, CFNumberGetTypeID, CFNumberGetValue,
    CFStringGetTypeID, CFTypeID, CFTypeRef, CGPoint, CGSize, CfOwned,
    K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_NO_VALUE,
    K_AX_ERROR_SUCCESS, K_AX_VALUE_TYPE_AXERROR, K_AX_VALUE_TYPE_CGPOINT, K_AX_VALUE_TYPE_CGSIZE,
    K_CF_NUMBER_SINT64_TYPE,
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

/// Bounds the next Accessibility calls on `el` by what is left until `deadline`.
/// Never inflates sub-10ms remaining time; fails if `AXUIElementSetMessagingTimeout` fails.
fn arm_timeout(el: AXUIElementRef, deadline: Instant) -> Result<(), String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("Accessibility scan timed out".into());
    }
    let raw = left.as_secs_f32();
    let secs = if raw > 0.0 { raw } else { f32::MIN_POSITIVE };
    let err = unsafe { AXUIElementSetMessagingTimeout(el, secs) };
    if err != K_AX_ERROR_SUCCESS {
        return Err(format!("AXUIElementSetMessagingTimeout failed: {err}"));
    }
    Ok(())
}

fn arm_opt_timeout(el: AXUIElementRef, deadline: Option<Instant>) -> Result<(), CoreError> {
    if let Some(dl) = deadline {
        arm_timeout(el, dl).map_err(macax_err)?;
    }
    Ok(())
}

/// Decodes a per-attribute `AXValue(kAXValueTypeAXError)` returned by
/// `AXUIElementCopyMultipleAttributeValues` when an attribute could not be read.
fn decode_ax_slot_error(val: CFTypeRef, ax_val_tid: CFTypeID) -> Option<AXError> {
    if val.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(val) != ax_val_tid {
            return None;
        }
        let mut err: AXError = K_AX_ERROR_SUCCESS;
        if AXValueGetValue(
            val,
            K_AX_VALUE_TYPE_AXERROR,
            (&mut err as *mut AXError).cast(),
        ) != 0
        {
            Some(err)
        } else {
            None
        }
    }
}

fn is_benign_missing_attr(err: AXError) -> bool {
    matches!(
        err,
        K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NO_VALUE | K_AX_ERROR_INVALID_UI_ELEMENT
    )
}

fn is_benign_absent_attr(err: AXError) -> bool {
    matches!(err, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NO_VALUE)
}

fn copy_ax_attr_checked(el: AXUIElementRef, attr: &str) -> Result<Option<CfOwned>, AXError> {
    let Some(key) = cf_string(attr) else {
        return Err(-1);
    };
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, key.as_ptr(), &mut out) };
    if err == K_AX_ERROR_SUCCESS {
        Ok(CfOwned::from_owned(out))
    } else if is_benign_absent_attr(err) {
        Ok(None)
    } else {
        Err(err)
    }
}

fn copy_ax_string_checked(el: AXUIElementRef, attr: &str) -> Result<Option<String>, String> {
    let val = copy_ax_attr_checked(el, attr).map_err(|e| format!("AXError {e}"))?;
    match val {
        None => Ok(None),
        Some(owned) => {
            if unsafe { CFGetTypeID(owned.as_ptr()) != CFStringGetTypeID() } {
                return Err(format!("attribute '{attr}' is not a CFString"));
            }
            cf_string_to_rust(owned.as_ptr())
                .map(Some)
                .ok_or_else(|| format!("attribute '{attr}' failed UTF-8 conversion"))
        }
    }
}

fn is_ax_text_bearing_role(role: &str) -> bool {
    matches!(
        role,
        "AXStaticText" | "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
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

fn toggle_state_opt(
    el: AXUIElementRef,
    role: &str,
    deadline: Option<Instant>,
) -> Result<Option<String>, CoreError> {
    if crate::model::ax_toggle_state(role, 0).is_none() {
        return Ok(None);
    }
    arm_opt_timeout(el, deadline)?;
    let Some(value) = copy_ax_attr(el, "AXValue") else {
        return Ok(None);
    };
    let mut number = 0_i64;
    unsafe {
        let tid = CFGetTypeID(value.as_ptr());
        if tid == CFBooleanGetTypeID() {
            number = i64::from(CFBooleanGetValue(value.as_ptr()));
        } else if tid != CFNumberGetTypeID()
            || CFNumberGetValue(
                value.as_ptr(),
                K_CF_NUMBER_SINT64_TYPE,
                (&mut number as *mut i64).cast(),
            ) == 0
        {
            return Ok(None);
        }
    }
    Ok(crate::model::ax_toggle_state(role, number).map(str::to_string))
}

fn copy_ax_bounds(el: AXUIElementRef) -> RectI32 {
    copy_ax_bounds_opt(el, None).unwrap_or_default()
}

fn copy_ax_bounds_opt(el: AXUIElementRef, deadline: Option<Instant>) -> Result<RectI32, CoreError> {
    let ax_val_tid = unsafe { AXValueGetTypeID() };
    arm_opt_timeout(el, deadline)?;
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
    arm_opt_timeout(el, deadline)?;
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
    Ok(match (pos, size) {
        (Some(p), Some(s)) => {
            let l = p.x.round() as i32;
            let t = p.y.round() as i32;
            let w = s.width.round().max(0.0) as i32;
            let h = s.height.round().max(0.0) as i32;
            RectI32::new(l, t, l.saturating_add(w), t.saturating_add(h))
        }
        _ => RectI32::default(),
    })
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
/// Global `CGEventPost` is never used in `STRICT_ISOLATED` mode.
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
            return Err(CoreError::TargetMismatch);
        };
        if unsafe { CFGetTypeID(windows_arr.as_ptr()) != CFArrayGetTypeID() } {
            return Err(CoreError::TargetMismatch);
        }
        let count = unsafe { CFArrayGetCount(windows_arr.as_ptr()) };
        let ax_tid = unsafe { AXUIElementGetTypeID() };
        let mut chosen = None;
        for idx in 0..count {
            let item = unsafe { CFArrayGetValueAtIndex(windows_arr.as_ptr(), idx) };
            if !item.is_null()
                && unsafe { CFGetTypeID(item) == ax_tid }
                && Self::matches_window(item, window)
                && chosen.replace(idx as usize).is_some()
            {
                return Err(CoreError::TargetMismatch);
            }
        }
        Ok((windows_arr, chosen.ok_or(CoreError::TargetMismatch)?))
    }

    /// Bounds of every `AXSecureTextField` in `window`, for masking screenshots. Fail-closed:
    /// missing permission, a timeout, an unreadable element role, a secure field without
    /// bounds, or a tree beyond the node/depth limits all return `Failed`.
    ///
    /// One Accessibility round trip per element (`AXUIElementCopyMultipleAttributeValues` for
    /// role, subrole and children), every call bounded by the remaining budget.
    pub fn secure_field_regions(window: &WindowInfo, budget: Duration) -> SecureFieldScan {
        match Self::scan_secure_fields(window, Instant::now() + budget) {
            Ok(regions) => SecureFieldScan::Complete {
                source: "ax_secure_text_field",
                regions,
            },
            Err(reason) => SecureFieldScan::failed(reason),
        }
    }

    fn scan_secure_fields(window: &WindowInfo, deadline: Instant) -> Result<Vec<RectI32>, String> {
        const MAX_NODES: usize = 20_000;
        const MAX_DEPTH: usize = 128;
        if !Self::is_trusted() {
            return Err("Accessibility permission is not granted".into());
        }
        let (_app, windows, root) = Self::window_element_before(window, deadline)?;
        let attrs = cf_string_array(&["AXRole", "AXSubrole", "AXChildren"])
            .ok_or("failed to allocate attribute names")?;
        let (array_tid, ax_tid, ax_val_tid) =
            unsafe { (CFArrayGetTypeID(), AXUIElementGetTypeID(), AXValueGetTypeID()) };
        // Child element references are borrowed from these arrays; keep them alive.
        let mut keep: Vec<CfOwned> = Vec::new();
        let mut stack: Vec<(AXUIElementRef, usize)> = vec![(root, 0)];
        let mut visited = 0usize;
        let mut regions = Vec::new();
        while let Some((el, depth)) = stack.pop() {
            visited += 1;
            if visited > MAX_NODES {
                return Err(format!("more than {MAX_NODES} elements"));
            }
            arm_timeout(el, deadline)?;
            let mut values: CFArrayRef = ptr::null();
            let err = unsafe {
                AXUIElementCopyMultipleAttributeValues(el, attrs.as_ptr(), 0, &mut values)
            };
            if err == K_AX_ERROR_INVALID_UI_ELEMENT {
                if depth == 0 {
                    return Err("target window disappeared during scan".into());
                }
                // A child element disappeared during the walk; it is no longer on screen.
                continue;
            }
            if err != K_AX_ERROR_SUCCESS {
                return Err(format!("AXError {err}"));
            }
            let values = CfOwned::from_owned(values).ok_or("no attribute values")?;
            if unsafe {
                CFGetTypeID(values.as_ptr()) != array_tid || CFArrayGetCount(values.as_ptr()) != 3
            } {
                return Err("malformed attribute values".into());
            }
            let slot = |i| unsafe { CFArrayGetValueAtIndex(values.as_ptr(), i) };
            let role = cf_string_to_rust(slot(0)).ok_or("element role unreadable")?;
            let subrole_val = slot(1);
            if let Some(slot_err) = decode_ax_slot_error(subrole_val, ax_val_tid) {
                if !is_benign_missing_attr(slot_err) {
                    return Err(format!("AXSubrole AXError {slot_err}"));
                }
            }
            let subrole = cf_string_to_rust(subrole_val);
            if is_macos_password_role(&role, subrole.as_deref()) {
                let bounds = copy_ax_bounds(el);
                if bounds.width() <= 0 || bounds.height() <= 0 {
                    return Err("secure field without bounds".into());
                }
                regions.push(bounds);
                continue;
            }
            let children = slot(2);
            if let Some(slot_err) = decode_ax_slot_error(children, ax_val_tid) {
                if !is_benign_missing_attr(slot_err) {
                    return Err(format!("AXChildren AXError {slot_err}"));
                }
            }
            let mut pushed_child = false;
            if !children.is_null() && unsafe { CFGetTypeID(children) == array_tid } {
                let count = unsafe { CFArrayGetCount(children) };
                if count > 0 && depth >= MAX_DEPTH {
                    return Err(format!("tree deeper than {MAX_DEPTH}"));
                }
                for idx in 0..count {
                    let child = unsafe { CFArrayGetValueAtIndex(children, idx) };
                    if !child.is_null() && unsafe { CFGetTypeID(child) == ax_tid } {
                        stack.push((child, depth + 1));
                        pushed_child = true;
                    }
                }
            }
            if pushed_child {
                keep.push(values);
            }
        }
        drop(windows);
        Ok(regions)
    }

    /// Like `find_window_element`, but every Accessibility call is bounded by `deadline`.
    /// Returns the application element, the `AXWindows` array, and the matching window
    /// (borrowed from that array).
    fn window_element_before(
        window: &WindowInfo,
        deadline: Instant,
    ) -> Result<(CfOwned, CfOwned, AXUIElementRef), String> {
        let pid = i32::try_from(window.pid).map_err(|_| "invalid pid".to_string())?;
        let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid) })
            .ok_or("AXUIElementCreateApplication returned null")?;
        arm_timeout(app.as_ptr(), deadline)?;
        let windows = copy_ax_attr(app.as_ptr(), "AXWindows")
            .filter(|arr| unsafe { CFGetTypeID(arr.as_ptr()) == CFArrayGetTypeID() })
            .ok_or("AXWindows unavailable")?;
        let ax_tid = unsafe { AXUIElementGetTypeID() };
        let mut chosen = None;
        for idx in 0..unsafe { CFArrayGetCount(windows.as_ptr()) } {
            let item = unsafe { CFArrayGetValueAtIndex(windows.as_ptr(), idx) };
            if item.is_null() || unsafe { CFGetTypeID(item) != ax_tid } {
                continue;
            }
            if Self::matches_window_before(item, window, deadline)?
                && chosen.replace(item).is_some()
            {
                return Err("window is ambiguous in Accessibility".into());
            }
        }
        let root = chosen.ok_or("window not found in Accessibility")?;
        Ok((app, windows, root))
    }

    fn matches_window_before(
        item: AXUIElementRef,
        window: &WindowInfo,
        deadline: Instant,
    ) -> Result<bool, String> {
        let bounds = copy_ax_bounds_opt(item, Some(deadline)).map_err(|e| e.to_string())?;
        if bounds == RectI32::default() || bounds != window.window_rect {
            return Ok(false);
        }
        if window.title.is_empty() {
            return Ok(true);
        }
        arm_timeout(item, deadline)?;
        Ok(copy_ax_string(item, "AXTitle").as_ref() == Some(&window.title))
    }

    /// True only when Accessibility confirms `window` is its application's focused window,
    /// so keys posted to the process land in it. Any error answers false.
    pub fn is_focused_window(window: &WindowInfo) -> bool {
        const PROBE: Duration = Duration::from_millis(500);
        let deadline = Instant::now() + PROBE;
        if !Self::is_trusted() {
            return false;
        }
        let Ok(pid) = i32::try_from(window.pid) else {
            return false;
        };
        let Some(app) = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid) }) else {
            return false;
        };
        if arm_timeout(app.as_ptr(), deadline).is_err() {
            return false;
        }
        let Some(focused) = copy_ax_attr(app.as_ptr(), "AXFocusedWindow") else {
            return false;
        };
        let is_element = unsafe { CFGetTypeID(focused.as_ptr()) == AXUIElementGetTypeID() };
        is_element
            && arm_timeout(focused.as_ptr(), deadline).is_ok()
            && Self::matches_window(focused.as_ptr(), window)
    }

    fn matches_window(item: AXUIElementRef, window: &WindowInfo) -> bool {
        let bounds = copy_ax_bounds(item);
        bounds != RectI32::default()
            && bounds == window.window_rect
            && (window.title.is_empty()
                || copy_ax_string(item, "AXTitle").as_ref() == Some(&window.title))
    }

    /// Captures a structured `AXUIElement` tree for `window` without stealing focus (FR-011).
    pub fn get_ui_tree(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let (windows_arr, win_idx) = Self::find_window_element(window)?;
        let max_depth = max_depth.clamp(1, 24);
        let max_nodes = max_nodes.clamp(1, 1500);
        let mut count = 0usize;
        let mut complete = true;

        let win_ref = unsafe { CFArrayGetValueAtIndex(windows_arr.as_ptr(), win_idx as isize) };
        let root = Self::build_node(
            window.pid,
            win_ref,
            &mut vec![win_idx],
            None,
            0,
            max_depth,
            max_nodes,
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

    /// Captures a structured `AXUIElement` tree strictly bounded by an absolute `deadline`.
    pub fn get_ui_tree_with_deadline(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        require_accessibility_trusted()?;
        let (_app, windows_arr, win_ref) =
            Self::window_element_before(window, deadline).map_err(macax_err)?;
        let max_depth = max_depth.clamp(1, 24);
        let max_nodes = max_nodes.clamp(1, 1500);
        let mut count = 0usize;
        let mut complete = true;

        let root = Self::build_node(
            window.pid,
            win_ref,
            &mut vec![0],
            None,
            0,
            max_depth,
            max_nodes,
            &mut count,
            &mut complete,
            Some(deadline),
        )?;
        drop(windows_arr);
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
        pid: u32,
        el: AXUIElementRef,
        path: &mut Vec<usize>,
        parent_id: Option<String>,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        count: &mut usize,
        complete: &mut bool,
        deadline: Option<Instant>,
    ) -> Result<UiElementNode, CoreError> {
        *count += 1;
        let element_id = encode_ax_element_id(pid, path);
        arm_opt_timeout(el, deadline)?;
        let role_res = copy_ax_string_checked(el, "AXRole");
        arm_opt_timeout(el, deadline)?;
        let subrole_res = copy_ax_string_checked(el, "AXSubrole");
        let (role, subrole, protection) = match (role_res, subrole_res) {
            (Ok(Some(r)), Ok(sr)) if !r.is_empty() => {
                let prot = if is_macos_password_role(&r, sr.as_deref()) {
                    FieldProtection::Protected
                } else {
                    FieldProtection::Public
                };
                (r, sr, prot)
            }
            (Ok(Some(r)), Err(_)) => {
                *complete = false;
                (r, None, FieldProtection::Unknown)
            }
            (_, Ok(sr)) => {
                *complete = false;
                ("AXUnknown".into(), sr, FieldProtection::Unknown)
            }
            (_, Err(_)) => {
                *complete = false;
                ("AXUnknown".into(), None, FieldProtection::Unknown)
            }
        };

        arm_opt_timeout(el, deadline)?;
        let title = match copy_ax_string_checked(el, "AXTitle") {
            Ok(v) => v.filter(|s| !s.is_empty()),
            Err(_) => {
                *complete = false;
                None
            }
        };
        let name = match title {
            Some(t) => t,
            None => {
                arm_opt_timeout(el, deadline)?;
                match copy_ax_string_checked(el, "AXDescription") {
                    Ok(v) => v.unwrap_or_default(),
                    Err(_) => {
                        *complete = false;
                        String::new()
                    }
                }
            }
        };
        arm_opt_timeout(el, deadline)?;
        let automation_id = copy_ax_string(el, "AXIdentifier").unwrap_or_default();
        arm_opt_timeout(el, deadline)?;
        let enabled = copy_ax_bool(el, "AXEnabled");
        let bounding_rect = copy_ax_bounds_opt(el, deadline)?;
        arm_opt_timeout(el, deadline)?;
        let mut supported_patterns = copy_ax_actions(el);
        if enabled.is_none() {
            supported_patterns.push("StateUnavailable".into());
        }

        // Protect AXSecureTextField plaintext (FR-029).
        let is_password = protection == FieldProtection::Protected;
        let toggle_state = if protection != FieldProtection::Public {
            None
        } else {
            toggle_state_opt(el, &role, deadline)?
        };
        let value = if is_password {
            Some("[REDACTED]".into())
        } else if protection != FieldProtection::Public || toggle_state.is_some() {
            None
        } else {
            arm_opt_timeout(el, deadline)?;
            match copy_ax_attr_checked(el, "AXValue") {
                Ok(None) => None,
                Ok(Some(owned)) => {
                    if unsafe { CFGetTypeID(owned.as_ptr()) == CFStringGetTypeID() } {
                        match cf_string_to_rust(owned.as_ptr()) {
                            Some(s) if !s.is_empty() => Some(s),
                            Some(_) => None,
                            None => {
                                *complete = false;
                                None
                            }
                        }
                    } else {
                        if is_ax_text_bearing_role(&role) {
                            *complete = false;
                        }
                        None
                    }
                }
                Err(_) => {
                    *complete = false;
                    None
                }
            }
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
            complete,
            deadline,
        )?;

        Ok(UiElementNode {
            element_id,
            name,
            control_type: role,
            automation_id,
            class_name: subrole.unwrap_or_else(|| "AXUIElement".into()),
            bounding_rect,
            enabled: enabled.unwrap_or(false),
            offscreen: false,
            value,
            toggle_state,
            supported_patterns,
            parent_id,
            children,
            protection,
        })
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
        complete: &mut bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<UiElementNode>, CoreError> {
        arm_opt_timeout(el, deadline)?;
        let child_arr = match copy_ax_attr_checked(el, "AXChildren") {
            Ok(Some(arr)) => arr,
            Ok(None) => return Ok(Vec::new()),
            Err(_) => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(macax_err("Accessibility scan timed out"));
                }
                *complete = false;
                return Ok(Vec::new());
            }
        };
        if unsafe { CFGetTypeID(child_arr.as_ptr()) != CFArrayGetTypeID() } {
            *complete = false;
            return Ok(Vec::new());
        }
        let n = unsafe { CFArrayGetCount(child_arr.as_ptr()) };
        if n < 0 {
            *complete = false;
            return Ok(Vec::new());
        }
        if n > 0 && (depth >= max_depth || *count >= max_nodes) {
            *complete = false;
            return Ok(Vec::new());
        }
        let ax_tid = unsafe { AXUIElementGetTypeID() };
        let mut children = Vec::new();
        for idx in 0..n {
            if *count >= max_nodes {
                *complete = false;
                break;
            }
            let ch = unsafe { CFArrayGetValueAtIndex(child_arr.as_ptr(), idx) };
            if ch.is_null() || unsafe { CFGetTypeID(ch) != ax_tid } {
                *complete = false;
                continue;
            }
            path.push(idx as usize);
            let node = Self::build_node(
                pid,
                ch,
                path,
                Some(parent_element_id.to_string()),
                depth + 1,
                max_depth,
                max_nodes,
                count,
                complete,
                deadline,
            )?;
            path.pop();
            children.push(node);
        }
        Ok(children)
    }

    /// Walks an `AXUIElement` path starting from `AXUIElementCreateApplication(pid)`
    /// and invokes `f` on the resolved element reference while keeping parent arrays alive.
    fn with_resolved_element<T, F>(
        window: Option<&WindowInfo>,
        pid: u32,
        indices: &[usize],
        f: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(AXUIElementRef) -> Result<T, CoreError>,
    {
        require_accessibility_trusted()?;
        let mut verified_root = if let Some(window) = window {
            if pid != window.pid || indices.is_empty() || indices.len() > 25 {
                return Err(CoreError::TargetMismatch);
            }
            let (array, selected) = Self::find_window_element(window)?;
            if selected != indices[0] {
                return Err(CoreError::TargetMismatch);
            }
            Some(array)
        } else {
            None
        };
        let pid_i32 = i32::try_from(pid).map_err(|_| macax_err("invalid PID"))?;
        let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })
            .ok_or_else(|| macax_err("AXUIElementCreateApplication failed"))?;

        // Keep every intermediate CFArray alive until `f` finishes so borrowed element refs remain valid.
        let mut owned_arrays: Vec<CfOwned> = Vec::with_capacity(indices.len());
        let mut current: AXUIElementRef = app.as_ptr();
        let ax_tid = unsafe { AXUIElementGetTypeID() };

        for (depth, &idx) in indices.iter().enumerate() {
            let attr = if depth == 0 {
                "AXWindows"
            } else {
                "AXChildren"
            };
            let arr = verified_root
                .take()
                .or_else(|| copy_ax_attr(current, attr))
                .ok_or_else(|| macax_err(format!("element missing {attr} at depth {depth}")))?;
            if unsafe { CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() } {
                return Err(macax_err(format!("{attr} is not a CFArray")));
            }
            let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
            if idx >= count.max(0) as usize {
                return Err(macax_err(format!(
                    "AX child index {idx} out of bounds (count={count}) at depth {depth}"
                )));
            }
            let next = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx as isize) };
            if next.is_null() || unsafe { CFGetTypeID(next) != ax_tid } {
                return Err(macax_err("resolved AX child is not an AXUIElement"));
            }
            if depth == 0 && window.is_some_and(|win| !Self::matches_window(next, win)) {
                return Err(CoreError::TargetMismatch);
            }
            current = next;
            owned_arrays.push(arr);
        }

        let mut actual_pid = 0;
        if unsafe { AXUIElementGetPid(current, &mut actual_pid) } != K_AX_ERROR_SUCCESS
            || actual_pid != pid_i32
        {
            return Err(CoreError::TargetMismatch);
        }
        let res = f(current);
        drop(owned_arrays);
        res
    }

    pub fn element_bounds(window: &WindowInfo, id: &str) -> Result<RectI32, CoreError> {
        let (pid, path) = decode_ax_element_id(id).ok_or(CoreError::TargetMismatch)?;
        Self::with_resolved_element(Some(window), pid, &path, |el| {
            let role = copy_ax_string(el, "AXRole").ok_or(CoreError::TargetMismatch)?;
            let subrole = copy_ax_string(el, "AXSubrole");
            if is_macos_password_role(&role, subrole.as_deref()) {
                return Err(CoreError::TargetMismatch);
            }
            Ok(copy_ax_bounds(el))
        })
    }

    pub fn is_password_element(element_id: &str) -> bool {
        Self::password_role(None, element_id)
    }

    pub fn is_password_in_window(window: &WindowInfo, element_id: &str) -> bool {
        Self::password_role(Some(window), element_id)
    }

    fn password_role(window: Option<&WindowInfo>, element_id: &str) -> bool {
        let Some((pid, indices)) = decode_ax_element_id(element_id) else {
            return true;
        };
        Self::with_resolved_element(window, pid, &indices, |el| {
            let role = copy_ax_string(el, "AXRole").ok_or(CoreError::TargetMismatch)?;
            let subrole = copy_ax_string(el, "AXSubrole");
            Ok(is_macos_password_role(&role, subrole.as_deref()))
        })
        .unwrap_or(true)
    }

    pub fn window_has_password_edit(window: &WindowInfo) -> bool {
        let Ok(tree) = Self::get_ui_tree(window, 6, 128) else {
            return true;
        };
        tree.element_count >= 128 || node_contains_password(&tree.root)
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

    fn supports_action_kind(&self, action: &InputAction) -> bool {
        action.element_backend() == Some(BackendKind::MacAx)
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let trusted = Self::is_trusted();
        let notes = if trusted {
            vec![
                "macOS AXUIElement Accessibility granted (non-interfering element actions)".into(),
                "Global CGEventPost is disabled in STRICT_ISOLATED; use AXUIElement, CDP, AppAdapter, or opt-in CGEventPostToPid for keyboard input".into(),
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
                Self::with_resolved_element(Some(window), pid, &indices, |el| match element_action {
                    ElementAction::SetValue { value } => {
                        let attr = cf_string("AXValue")
                            .ok_or_else(|| macax_err("failed to allocate AXValue CFString"))?;
                        let mut writable = 0;
                        if unsafe { AXUIElementIsAttributeSettable(el, attr.as_ptr(), &mut writable) } != K_AX_ERROR_SUCCESS
                            || writable == 0 || copy_ax_bool(el, "AXEnabled") == Some(false) {
                            return Err(CoreError::TargetMismatch);
                        }
                        let val_cf = cf_string(value)
                            .ok_or_else(|| macax_err("failed to allocate value CFString"))?;
                        check()?;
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
                            ElementAction::Select => "AXSelect",
                            ElementAction::Expand => "AXExpand",
                            ElementAction::Collapse => "AXCollapse",
                            ElementAction::Toggle if copy_ax_bool(el, "AXValue").is_none()
                                && !matches!(copy_ax_string(el, "AXRole").as_deref(), Some("AXCheckBox" | "AXSwitch")) =>
                                return Err(CoreError::TargetMismatch),
                            _ => "AXPress",
                        };
                        if copy_ax_bool(el, "AXEnabled") == Some(false)
                            || !copy_ax_actions(el).iter().any(|name| name == action_name) {
                            return Err(CoreError::TargetMismatch);
                        }
                        check()?;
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
