use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ElementAction, EngineState,
    ExecutionOutcome, FieldProtection, InputAction, InputBackend, RectI32, SideEffectReport,
    UiElementNode, UiTreeSnapshot, VerificationStatus, WindowInfo,
};
use crunch_mouse_runtime::SecureFieldScan;
use windows::core::{Interface, BSTR, HRESULT, VARIANT};
use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    AutomationElementMode_None, CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2,
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, ScrollAmount_LargeDecrement,
    ScrollAmount_LargeIncrement, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
    ScrollAmount_SmallIncrement, ToggleState_Indeterminate, ToggleState_Off, ToggleState_On,
    TreeScope_Subtree, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId,
    UIA_E_NOTSUPPORTED, UIA_EditControlTypeId, UIA_ExpandCollapsePatternId,
    UIA_GroupControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
    UIA_InvokePatternId, UIA_IsPasswordPropertyId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_PaneControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_ScrollBarControlTypeId, UIA_ScrollPatternId, UIA_SelectionItemPatternId,
    UIA_SliderControlTypeId, UIA_StatusBarControlTypeId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TextControlTypeId, UIA_TitleBarControlTypeId,
    UIA_TogglePatternId, UIA_ToolBarControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId, UIA_CONTROLTYPE_ID,
};

use crate::window_discovery::{get_foreground_hwnd, u64_to_hwnd};

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, CoreError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in STA mode; safe to use COM without uninit.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("CoInitializeEx failed: {hr:?}"),
            })
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Non-interfering UI Automation backend (FR-005 / FR-011).
#[derive(Debug, Default)]
pub struct UiAutomationBackend;

impl UiAutomationBackend {
    pub fn new() -> Self {
        Self
    }

    fn create_uia() -> Result<(ComGuard, IUIAutomation), CoreError> {
        Self::create_uia_bounded(2_000, 3_000)
    }

    fn create_uia_bounded(
        connection_ms: u32,
        transaction_ms: u32,
    ) -> Result<(ComGuard, IUIAutomation), CoreError> {
        let guard = ComGuard::init()?;
        // Prefer CUIAutomation8 so we can bound connection & transaction timeouts via IUIAutomation2,
        // preventing indefinite hangs on headless Windows Server CI or stalled target windows.
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
                .or_else(|_| unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("CoCreateInstance(CUIAutomation) failed: {e}"),
                })?;
        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
            unsafe {
                let _ = uia2.SetConnectionTimeout(connection_ms);
                let _ = uia2.SetTransactionTimeout(transaction_ms);
            }
        }
        Ok((guard, uia))
    }

    /// Bounding rectangles of every `IsPassword == true` element under `window`, in physical
    /// desktop pixels. One provider-side `FindAllBuildCache` call with only the bounding
    /// rectangle cached keeps this cheap; values are never requested.
    pub fn secure_field_regions(window: &WindowInfo, budget: Duration) -> SecureFieldScan {
        let ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX).clamp(100, 5_000);
        // CUIAutomation (v1) cannot bound a stalled provider. Require the v8 timeouts.
        let Ok((_guard, uia)) = Self::create_uia_bounded(ms, ms) else {
            return SecureFieldScan::failed("UI Automation unavailable");
        };
        if uia.cast::<IUIAutomation2>().is_err() {
            return SecureFieldScan::failed("UI Automation timeouts unavailable");
        }
        let scan = || -> windows::core::Result<Vec<RectI32>> {
            let root = unsafe { uia.ElementFromHandle(u64_to_hwnd(window.hwnd)) }?;
            let condition = unsafe {
                uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &VARIANT::from(true))
            }?;
            let cache = unsafe { uia.CreateCacheRequest() }?;
            unsafe {
                cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
                cache.SetAutomationElementMode(AutomationElementMode_None)?;
            }
            let found = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &condition, &cache) }?;
            let count = unsafe { found.Length() }?;
            let mut regions = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
            for i in 0..count {
                let r = unsafe { found.GetElement(i)?.CachedBoundingRectangle() }?;
                regions.push(RectI32::new(r.left, r.top, r.right, r.bottom));
            }
            Ok(regions)
        };
        match scan() {
            Ok(regions) => SecureFieldScan::Complete {
                source: "uia_is_password",
                regions,
            },
            Err(e) => SecureFieldScan::failed(format!("UI Automation 0x{:08X}", e.code().0)),
        }
    }

    fn create_uia_strict_deadline(
        deadline: Instant,
    ) -> Result<(ComGuard, IUIAutomation, IUIAutomation2), CoreError> {
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: "ui tree poll timed out before UIA init".into(),
            });
        }
        let guard = ComGuard::init()?;
        // Strict deadline mode requires CUIAutomation8 + IUIAutomation2 timeouts (no v1 fallback).
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.map_err(
                |e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("CoCreateInstance(CUIAutomation8) failed: {e}"),
                },
            )?;
        let uia2 = uia
            .cast::<IUIAutomation2>()
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("IUIAutomation2 cast failed: {e}"),
            })?;
        Self::rearm_uia_deadline(&uia2, deadline)?;
        Ok((guard, uia, uia2))
    }

    fn rearm_uia_deadline(uia2: &IUIAutomation2, deadline: Instant) -> Result<(), CoreError> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: "ui tree poll timed out".into(),
            });
        }
        let ms = u32::try_from(rem.as_millis()).unwrap_or(u32::MAX).max(1);
        unsafe {
            uia2.SetConnectionTimeout(ms).map_err(|e| {
                CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("SetConnectionTimeout failed: {e}"),
                }
            })?;
            uia2.SetTransactionTimeout(ms).map_err(|e| {
                CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("SetTransactionTimeout failed: {e}"),
                }
            })?;
        }
        Ok(())
    }

    /// Captures a structured UI Automation tree for `window` without stealing focus (FR-011).
    pub fn get_ui_tree(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let (_guard, uia) = Self::create_uia()?;
        let hwnd = u64_to_hwnd(window.hwnd);
        let root_el = unsafe { uia.ElementFromHandle(hwnd) }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ElementFromHandle failed: {e}"),
            }
        })?;
        let walker = unsafe { uia.ControlViewWalker() }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ControlViewWalker failed: {e}"),
            }
        })?;

        let mut count = 0usize;
        let mut complete = true;
        let root = Self::build_node(
            &walker,
            &root_el,
            "uia:0",
            None,
            0,
            max_depth,
            max_nodes.max(1),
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

    /// Captures a structured UI Automation tree strictly bounded by an absolute `deadline`.
    pub fn get_ui_tree_with_deadline(
        window: &WindowInfo,
        max_depth: usize,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<UiTreeSnapshot, CoreError> {
        let (_guard, uia, uia2) = Self::create_uia_strict_deadline(deadline)?;
        Self::rearm_uia_deadline(&uia2, deadline)?;
        let hwnd = u64_to_hwnd(window.hwnd);
        let root_el = unsafe { uia.ElementFromHandle(hwnd) }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ElementFromHandle failed: {e}"),
            }
        })?;
        Self::rearm_uia_deadline(&uia2, deadline)?;
        let walker = unsafe { uia.ControlViewWalker() }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ControlViewWalker failed: {e}"),
            }
        })?;

        let mut count = 0usize;
        let mut complete = true;
        let root = Self::build_node(
            &walker,
            &root_el,
            "uia:0",
            None,
            0,
            max_depth,
            max_nodes.max(1),
            &mut count,
            &mut complete,
            Some((&uia2, deadline)),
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

    /// Finds a specific UI element's bounding rect by its `element_id` (for element capture, FR-009).
    pub fn get_element_rect(window: &WindowInfo, element_id: &str) -> Result<RectI32, CoreError> {
        let (_guard, uia) = Self::create_uia()?;
        let el = Self::locate_element(&uia, window, element_id)?;
        if !unsafe { el.CurrentProcessId() }
            .is_ok_and(|pid| u32::try_from(pid).ok() == Some(window.pid))
            || !unsafe { el.CurrentIsPassword() }.is_ok_and(|flag| !flag.as_bool())
        {
            return Err(CoreError::TargetMismatch);
        }
        let r = unsafe { el.CurrentBoundingRectangle() }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("CurrentBoundingRectangle failed: {e}"),
            }
        })?;
        Ok(RectI32::new(r.left, r.top, r.right, r.bottom))
    }

    /// Computes a lightweight hash of the window's UI tree for before/after verification (FR-012).
    pub fn compute_tree_digest(window: &WindowInfo) -> Option<u64> {
        let tree = Self::get_ui_tree(window, 4, 128).ok()?;
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        fn walk(node: &UiElementNode, hash: &mut u64) {
            for s in [
                node.element_id.as_str(),
                node.name.as_str(),
                node.control_type.as_str(),
                node.value.as_deref().unwrap_or(""),
                node.toggle_state.as_deref().unwrap_or(""),
            ] {
                for b in s.as_bytes() {
                    *hash ^= u64::from(*b);
                    *hash = hash.wrapping_mul(0x0100_0000_01b3);
                }
            }
            for child in &node.children {
                walk(child, hash);
            }
        }
        walk(&tree.root, &mut hash);
        Some(hash)
    }

    /// Checks whether a specific UI element is marked `IsPassword` by UI Automation (FR-029/030).
    pub fn is_password_element(window: &WindowInfo, element_id: &str) -> bool {
        let Ok((_guard, uia)) = Self::create_uia() else {
            return true;
        };
        let Ok(el) = Self::locate_element(&uia, window, element_id) else {
            return true;
        };
        unsafe { el.CurrentIsPassword() }
            .map(|b| b.as_bool())
            .unwrap_or(true)
    }

    /// Checks whether any visible Edit control in `window` is a password field (`IsPassword == true`).
    pub fn window_has_password_edit(window: &WindowInfo) -> bool {
        let Ok((_guard, uia)) = Self::create_uia() else {
            return true;
        };
        let hwnd = u64_to_hwnd(window.hwnd);
        let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
            return true;
        };
        let Ok(walker) = (unsafe { uia.ControlViewWalker() }) else {
            return true;
        };
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(root);
        let mut visited = 0usize;
        while let Some(el) = queue.pop_front() {
            visited += 1;
            if visited > 128 {
                break;
            }
            if unsafe { el.CurrentIsPassword() }
                .map(|b| b.as_bool())
                .unwrap_or(true)
            {
                return true;
            }
            if let Ok(mut child) = unsafe { walker.GetFirstChildElement(&el) } {
                loop {
                    if visited + queue.len() >= 128 {
                        return true;
                    }
                    queue.push_back(child.clone());
                    match unsafe { walker.GetNextSiblingElement(&child) } {
                        Ok(next) => child = next,
                        Err(_) => break,
                    }
                }
            }
        }
        false
    }

    fn rearm_if_deadline(
        deadline_ctx: Option<(&IUIAutomation2, Instant)>,
    ) -> Result<(), CoreError> {
        if let Some((uia2, deadline)) = deadline_ctx {
            Self::rearm_uia_deadline(uia2, deadline)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        walker: &IUIAutomationTreeWalker,
        el: &IUIAutomationElement,
        id: &str,
        parent_id: Option<String>,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        count: &mut usize,
        complete: &mut bool,
        deadline_ctx: Option<(&IUIAutomation2, Instant)>,
    ) -> Result<UiElementNode, CoreError> {
        *count += 1;

        Self::rearm_if_deadline(deadline_ctx)?;
        let protection = match unsafe { el.CurrentIsPassword() } {
            Ok(flag) if !flag.as_bool() => FieldProtection::Public,
            Ok(_) => FieldProtection::Protected,
            Err(_) => {
                *complete = false;
                FieldProtection::Unknown
            }
        };

        Self::rearm_if_deadline(deadline_ctx)?;
        let name = match unsafe { el.CurrentName() } {
            Ok(b) => b.to_string(),
            Err(_) => {
                *complete = false;
                String::new()
            }
        };
        Self::rearm_if_deadline(deadline_ctx)?;
        let automation_id = unsafe { el.CurrentAutomationId() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        Self::rearm_if_deadline(deadline_ctx)?;
        let class_name = unsafe { el.CurrentClassName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        Self::rearm_if_deadline(deadline_ctx)?;
        let control_type = unsafe { el.CurrentControlType() }
            .map(control_type_name)
            .unwrap_or("Unknown")
            .to_string();
        Self::rearm_if_deadline(deadline_ctx)?;
        let bounding_rect = unsafe { el.CurrentBoundingRectangle() }
            .map(|r| RectI32::new(r.left, r.top, r.right, r.bottom))
            .unwrap_or_default();
        Self::rearm_if_deadline(deadline_ctx)?;
        let enabled = unsafe { el.CurrentIsEnabled() }.ok().map(|b| b.as_bool());
        Self::rearm_if_deadline(deadline_ctx)?;
        let offscreen = unsafe { el.CurrentIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(true);

        let mut supported_patterns = Vec::new();
        if enabled.is_none() {
            supported_patterns.push("StateUnavailable".into());
        }
        let enabled = enabled.unwrap_or(false);
        let mut value = None;
        let mut toggle_state = None;

        Self::rearm_if_deadline(deadline_ctx)?;
        if unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
            .is_ok()
        {
            supported_patterns.push("Invoke".to_string());
        }
        Self::rearm_if_deadline(deadline_ctx)?;
        match unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) } {
            Ok(vp) => {
                supported_patterns.push("Value".to_string());
                if protection == FieldProtection::Public {
                    Self::rearm_if_deadline(deadline_ctx)?;
                    match unsafe { vp.CurrentValue() } {
                        Ok(v) => value = Some(v.to_string()),
                        Err(_) => *complete = false,
                    }
                }
            }
            Err(err) if is_uia_pattern_absent(err.code()) => {}
            Err(_) => {
                *complete = false;
            }
        }
        Self::rearm_if_deadline(deadline_ctx)?;
        if let Ok(tp) =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
        {
            supported_patterns.push("Toggle".to_string());
            Self::rearm_if_deadline(deadline_ctx)?;
            if let Ok(st) = unsafe { tp.CurrentToggleState() } {
                let s = if st == ToggleState_On {
                    "on"
                } else if st == ToggleState_Off {
                    "off"
                } else if st == ToggleState_Indeterminate {
                    "indeterminate"
                } else {
                    "unknown"
                };
                toggle_state = Some(s.to_string());
            }
        }
        Self::rearm_if_deadline(deadline_ctx)?;
        if unsafe {
            el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )
        }
        .is_ok()
        {
            supported_patterns.push("ExpandCollapse".to_string());
        }
        Self::rearm_if_deadline(deadline_ctx)?;
        if unsafe { el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) }
            .is_ok()
        {
            supported_patterns.push("Scroll".to_string());
        }
        Self::rearm_if_deadline(deadline_ctx)?;
        if unsafe {
            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        }
        .is_ok()
        {
            supported_patterns.push("SelectionItem".to_string());
        }

        let mut children = Vec::new();
        Self::rearm_if_deadline(deadline_ctx)?;
        match unsafe { walker.GetFirstChildElement(el) } {
            Ok(mut child) => {
                if depth >= max_depth || *count >= max_nodes {
                    *complete = false;
                } else {
                    let mut idx = 0usize;
                    loop {
                        if *count >= max_nodes {
                            *complete = false;
                            break;
                        }
                        let child_id = format!("{id}.{idx}");
                        children.push(Self::build_node(
                            walker,
                            &child,
                            &child_id,
                            Some(id.to_string()),
                            depth + 1,
                            max_depth,
                            max_nodes,
                            count,
                            complete,
                            deadline_ctx,
                        )?);
                        idx += 1;
                        Self::rearm_if_deadline(deadline_ctx)?;
                        match unsafe { walker.GetNextSiblingElement(&child) } {
                            Ok(next) => child = next,
                            Err(err) if is_uia_walker_end(err.code()) => break,
                            Err(_) => {
                                if deadline_ctx.is_some_and(|(_, dl)| Instant::now() >= dl) {
                                    return Err(CoreError::BackendExecutionFailed {
                                        backend: "ui_automation".into(),
                                        message: "ui tree poll timed out".into(),
                                    });
                                }
                                *complete = false;
                                break;
                            }
                        }
                    }
                }
            }
            Err(err) if is_uia_walker_end(err.code()) => {}
            Err(_) => {
                if deadline_ctx.is_some_and(|(_, dl)| Instant::now() >= dl) {
                    return Err(CoreError::BackendExecutionFailed {
                        backend: "ui_automation".into(),
                        message: "ui tree poll timed out".into(),
                    });
                }
                *complete = false;
            }
        }

        Ok(UiElementNode {
            element_id: id.to_string(),
            name,
            control_type,
            automation_id,
            class_name,
            bounding_rect,
            enabled,
            offscreen,
            value,
            toggle_state,
            supported_patterns,
            parent_id,
            children,
            protection,
        })
    }

    fn locate_element(
        uia: &IUIAutomation,
        window: &WindowInfo,
        element_id: &str,
    ) -> Result<IUIAutomationElement, CoreError> {
        let hwnd = u64_to_hwnd(window.hwnd);
        let root = unsafe { uia.ElementFromHandle(hwnd) }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ElementFromHandle failed: {e}"),
            }
        })?;
        let walker = unsafe { uia.ControlViewWalker() }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!("ControlViewWalker failed: {e}"),
            }
        })?;

        if let Some(path) = element_id.strip_prefix("uia:") {
            if path.len() > 512 || path.split('.').count() > 65 {
                return Err(CoreError::TargetMismatch);
            }
            let mut segments = path.split('.');
            let first = segments.next();
            if first != Some("0") {
                return Err(CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("invalid uia path '{element_id}'"),
                });
            }
            let mut current = root;
            for seg in segments {
                let target_idx: usize = seg.parse().map_err(|_| CoreError::TargetMismatch)?;
                if target_idx > 4096 {
                    return Err(CoreError::TargetMismatch);
                }
                let mut child = unsafe { walker.GetFirstChildElement(&current) }.map_err(|_| {
                    CoreError::BackendExecutionFailed {
                        backend: "ui_automation".into(),
                        message: format!("element '{element_id}' not found (no children)"),
                    }
                })?;
                for _ in 0..target_idx {
                    child = unsafe { walker.GetNextSiblingElement(&child) }.map_err(|_| {
                        CoreError::BackendExecutionFailed {
                            backend: "ui_automation".into(),
                            message: format!("element '{element_id}' sibling index out of range"),
                        }
                    })?;
                }
                current = child;
            }
            return Ok(current);
        }

        // Also allow locating by `aid:<automation_id>` or `name:<name>` via BFS.
        let (match_aid, target_val) = if let Some(aid) = element_id.strip_prefix("aid:") {
            (true, aid)
        } else if let Some(nm) = element_id.strip_prefix("name:") {
            (false, nm)
        } else {
            return Err(CoreError::BackendExecutionFailed {
                backend: "ui_automation".into(),
                message: format!(
                    "unsupported element_id '{element_id}' (expected 'uia:0...', 'aid:...', or 'name:...')"
                ),
            });
        };

        if target_val.trim().is_empty() {
            return Err(CoreError::TargetMismatch);
        }
        let mut matched = None;
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(root);
        let mut visited = 0usize;
        while let Some(el) = queue.pop_front() {
            visited += 1;
            if visited > 512 {
                return Err(CoreError::TargetMismatch);
            }
            let candidate = if match_aid {
                unsafe { el.CurrentAutomationId() }
                    .map(|b| b.to_string())
                    .unwrap_or_default()
            } else {
                unsafe { el.CurrentName() }
                    .map(|b| b.to_string())
                    .unwrap_or_default()
            };
            if candidate == target_val && matched.replace(el.clone()).is_some() {
                return Err(CoreError::TargetMismatch);
            }
            if let Ok(mut child) = unsafe { walker.GetFirstChildElement(&el) } {
                loop {
                    if visited + queue.len() >= 512 {
                        return Err(CoreError::TargetMismatch);
                    }
                    queue.push_back(child.clone());
                    match unsafe { walker.GetNextSiblingElement(&child) } {
                        Ok(next) => child = next,
                        Err(_) => break,
                    }
                }
            }
        }
        matched.ok_or(CoreError::TargetMismatch)
    }
}

impl InputBackend for UiAutomationBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::UiAutomation
    }

    fn supports_action_kind(&self, action: &InputAction) -> bool {
        action.element_backend() == Some(BackendKind::UiAutomation)
    }

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities {
        let mut notes = vec![
            "Executes UI Automation patterns (Invoke, Value, Toggle, ExpandCollapse, Scroll, SelectionItem) without SetFocus".into(),
        ];
        if window.class_name.contains("ApplicationFrameWindow")
            || window.app_name.eq_ignore_ascii_case("applicationframehost.exe")
        {
            notes.push(
                "UWP/XAML apps (ApplicationFrameHost.exe) may self-activate and steal foreground focus on InvokePattern::Invoke() and absorb the first inactive invoke; check side_effects.changed_foreground_window and focus_warning".into(),
            );
        }
        BackendCapabilities {
            kind: BackendKind::UiAutomation,
            supported_ops: vec![AllowedOp::InvokeElement, AllowedOp::ReadUiTree],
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
        let InputAction::InvokeElement {
            element_id,
            element_action,
        } = action
        else {
            return Err(CoreError::NoCompatibleBackend {
                reason: "ui_automation handles invoke_element actions".into(),
            });
        };

        let start = Instant::now();
        let before_fg = get_foreground_hwnd();

        let (_guard, uia) = Self::create_uia()?;
        let el = Self::locate_element(&uia, window, element_id)?;

        if !unsafe { el.CurrentIsEnabled() }.is_ok_and(|v| v.as_bool())
            || !unsafe { el.CurrentProcessId() }
                .is_ok_and(|pid| u32::try_from(pid).ok() == Some(window.pid))
        {
            return Err(CoreError::TargetMismatch);
        }
        if matches!(element_action, ElementAction::Invoke)
            && (window.class_name.contains("ApplicationFrameWindow")
                || window.class_name.contains("WinUIDesktopWin32WindowClass")
                || window
                    .app_name
                    .eq_ignore_ascii_case("applicationframehost.exe"))
        {
            return Err(CoreError::PermissionDenied {
                agent_id: "ui_automation".into(),
                operation: "invoke".into(),
                reason: "Skipped Invoke to preserve focus / フォーカス維持のため実行を見送りました"
                    .into(),
            });
        }
        check()?;
        let evidence = match element_action {
            ElementAction::Invoke => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("element '{element_id}' does not support InvokePattern: {e}"),
                })?;
                check()?;
                unsafe { pat.Invoke() }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("InvokePattern.Invoke failed: {e}"),
                })?;
                "uia_invoke_succeeded".to_string()
            }
            ElementAction::SetValue { value } => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("element '{element_id}' does not support ValuePattern: {e}"),
                })?;
                let bstr = BSTR::from(value.as_str());
                check()?;
                unsafe { pat.SetValue(&bstr) }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("ValuePattern.SetValue failed: {e}"),
                })?;
                let readback = if matches!(unsafe { el.CurrentIsPassword() }, Ok(flag) if !flag.as_bool())
                {
                    unsafe { pat.CurrentValue() }.map(|b| b.to_string()).ok()
                } else {
                    None
                };
                if readback.as_deref() == Some(value.as_str()) {
                    "uia_value_verified_readback".to_string()
                } else {
                    "uia_set_value_dispatched".to_string()
                }
            }
            ElementAction::Toggle => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("element '{element_id}' does not support TogglePattern: {e}"),
                })?;
                let before_state = unsafe { pat.CurrentToggleState() }.ok();
                check()?;
                unsafe { pat.Toggle() }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("TogglePattern.Toggle failed: {e}"),
                })?;
                let after_state = unsafe { pat.CurrentToggleState() }.ok();
                if before_state.is_some() && after_state.is_some() && before_state != after_state {
                    "uia_toggle_state_changed".to_string()
                } else {
                    "uia_toggle_dispatched".to_string()
                }
            }
            ElementAction::Expand => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("ExpandCollapsePattern unavailable: {e}"),
                })?;
                check()?;
                unsafe { pat.Expand() }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("Expand failed: {e}"),
                })?;
                "uia_expand_succeeded".to_string()
            }
            ElementAction::Collapse => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("ExpandCollapsePattern unavailable: {e}"),
                })?;
                check()?;
                unsafe { pat.Collapse() }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("Collapse failed: {e}"),
                })?;
                "uia_collapse_succeeded".to_string()
            }
            ElementAction::Scroll {
                vertical,
                horizontal,
            } => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("ScrollPattern unavailable: {e}"),
                })?;
                let h = match *horizontal {
                    x if x <= -2 => ScrollAmount_LargeDecrement,
                    -1 => ScrollAmount_SmallDecrement,
                    0 => ScrollAmount_NoAmount,
                    1 => ScrollAmount_SmallIncrement,
                    _ => ScrollAmount_LargeIncrement,
                };
                let v = match *vertical {
                    y if y <= -2 => ScrollAmount_LargeDecrement,
                    -1 => ScrollAmount_SmallDecrement,
                    0 => ScrollAmount_NoAmount,
                    1 => ScrollAmount_SmallIncrement,
                    _ => ScrollAmount_LargeIncrement,
                };
                check()?;
                unsafe { pat.Scroll(h, v) }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("Scroll failed: {e}"),
                })?;
                "uia_scroll_succeeded".to_string()
            }
            ElementAction::Select => {
                let pat = unsafe {
                    el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                }
                .map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("SelectionItemPattern unavailable: {e}"),
                })?;
                check()?;
                unsafe { pat.Select() }.map_err(|e| CoreError::BackendExecutionFailed {
                    backend: "ui_automation".into(),
                    message: format!("Select failed: {e}"),
                })?;
                "uia_select_succeeded".to_string()
            }
        };

        let after_fg = get_foreground_hwnd();
        let changed_fg = before_fg != after_fg;
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        let focus_warning = if changed_fg {
            Some(format!(
                "target app '{}' ({}) self-activated and changed foreground focus during UIA action; UWP/XAML apps may force activation on Invoke() and absorb the first inactive click — verify target state before continuing",
                window.app_name, window.class_name
            ))
        } else {
            None
        };

        let verification = if evidence.contains("verified") || evidence.contains("changed") {
            VerificationStatus::Verified { evidence }
        } else if changed_fg {
            VerificationStatus::Unverified {
                reason: format!(
                    "{evidence}; WARNING: target app '{}' self-activated foreground focus during UIA action (verify target state)",
                    window.app_name
                ),
            }
        } else {
            VerificationStatus::Unverified {
                reason: format!("{evidence}; awaiting external verification"),
            }
        };

        Ok(ExecutionOutcome {
            backend: BackendKind::UiAutomation,
            dispatched: true,
            verification,
            side_effects: SideEffectReport {
                // Non-interfering UIA patterns never move the physical OS cursor; concurrent
                // human mouse movement during dispatch must not be misattributed to the AI.
                moved_physical_cursor: false,
                changed_foreground_window: changed_fg,
                modified_clipboard: false,
                dispatched_to_target: true,
                may_have_executed: true,
                focus_warning,
            },
            latency_ms,
            diff: None,
        })
    }
}

fn is_uia_pattern_absent(code: HRESULT) -> bool {
    code == S_OK
        || code == E_NOINTERFACE
        || code == E_NOTIMPL
        || code == HRESULT(UIA_E_NOTSUPPORTED as i32)
}

fn is_uia_walker_end(code: HRESULT) -> bool {
    code == S_OK
}

#[allow(non_upper_case_globals)]
fn control_type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id {
        UIA_ButtonControlTypeId => "Button",
        UIA_CheckBoxControlTypeId => "CheckBox",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_DocumentControlTypeId => "Document",
        UIA_EditControlTypeId => "Edit",
        UIA_GroupControlTypeId => "Group",
        UIA_HyperlinkControlTypeId => "Hyperlink",
        UIA_ImageControlTypeId => "Image",
        UIA_ListControlTypeId => "List",
        UIA_ListItemControlTypeId => "ListItem",
        UIA_MenuBarControlTypeId => "MenuBar",
        UIA_MenuControlTypeId => "Menu",
        UIA_MenuItemControlTypeId => "MenuItem",
        UIA_PaneControlTypeId => "Pane",
        UIA_RadioButtonControlTypeId => "RadioButton",
        UIA_ScrollBarControlTypeId => "ScrollBar",
        UIA_SliderControlTypeId => "Slider",
        UIA_StatusBarControlTypeId => "StatusBar",
        UIA_TabControlTypeId => "Tab",
        UIA_TabItemControlTypeId => "TabItem",
        UIA_TextControlTypeId => "Text",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_TreeControlTypeId => "Tree",
        UIA_TreeItemControlTypeId => "TreeItem",
        UIA_WindowControlTypeId => "Window",
        _ => "Control",
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn uia_pattern_absence_and_walker_end_classification() {
        assert!(is_uia_pattern_absent(S_OK));
        assert!(is_uia_pattern_absent(windows::core::Error::empty().code()));
        assert!(is_uia_pattern_absent(E_NOINTERFACE));
        assert!(is_uia_pattern_absent(E_NOTIMPL));
        assert!(is_uia_pattern_absent(HRESULT(UIA_E_NOTSUPPORTED as i32)));
        assert!(!is_uia_pattern_absent(E_FAIL));

        assert!(is_uia_walker_end(S_OK));
        assert!(is_uia_walker_end(windows::core::Error::empty().code()));
        assert!(!is_uia_walker_end(E_FAIL));
    }

    #[test]
    fn uia_tree_with_deadline_is_complete_for_window_without_value_pattern_nodes() {
        let app = crate::test_app::TestWin32App::spawn("crunch-mouse-uia-complete", 120, 120, 320, 220)
            .expect("spawn test app");
        let win = crate::window_discovery::resolve_window_id(
            app.window_id().expect("window_id"),
            &|_| None,
        )
            .expect("resolve test app");
        let tree = UiAutomationBackend::get_ui_tree_with_deadline(
            &win,
            8,
            512,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("get_ui_tree_with_deadline");
        assert!(tree.complete, "TestWin32App tree without ValuePattern controls should be complete");
        assert_eq!(tree.root.protection, FieldProtection::Public);
    }
}
