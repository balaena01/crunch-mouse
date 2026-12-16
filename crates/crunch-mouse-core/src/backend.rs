use serde::{Deserialize, Serialize};

use crate::cursor::MouseButton;
use crate::diff::ImageDiffResult;
use crate::error::CoreError;
use crate::mode::OperationMode;
use crate::permissions::AllowedOp;
use crate::ui::UiSnapshotDigest;
use crate::window::WindowInfo;

/// Pluggable input backend identifiers across Windows, Linux, and macOS (FR-005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    // Windows native
    Win32Message,
    UiAutomation,
    // Cross-platform IPC / protocol backends
    Cdp,
    AppAdapter,
    // Windows physical input (interfering)
    SendInput,
    // Linux backends
    AtSpi2,
    X11SendEvent,
    VirtualDisplayInput,
    WaylandEi,
    // macOS backends
    MacAx,
    QuartzEvent,
}

impl BackendKind {
    /// Chromium can activate a sibling HWND on button-down or UIA Invoke.
    /// Wheel events can reach a sibling and keyboard delivery is not assured.
    /// Keep this check independent of the registered adapter/CDP candidates.
    pub fn strict_input_denial(self, window: &WindowInfo, op: AllowedOp) -> Option<&'static str> {
        let unsafe_route = match self {
            Self::Win32Message => matches!(
                op,
                AllowedOp::Click
                    | AllowedOp::DoubleClick
                    | AllowedOp::MouseDownUp
                    | AllowedOp::Drag
                    | AllowedOp::Scroll
                    | AllowedOp::TypeText
                    | AllowedOp::PressKey
                    | AllowedOp::KeyCombo
            ),
            Self::UiAutomation => op == AllowedOp::InvokeElement,
            _ => false,
        };
        let unknown = window.app_name.is_empty() || window.app_name.starts_with("pid-");
        (unsafe_route
            && (window.app_name.eq_ignore_ascii_case("chrome.exe")
                || (unknown && window.class_name.starts_with("Chrome_WidgetWin"))))
        .then_some(
            "No native input sent. Chromium may transfer focus or route input to another window. Use a window-specific adapter or a uniquely matched CDP page. / 前面移動や別窓への誤入力を防ぐため、Chromiumへのネイティブ入力を見送りました。窓を特定できるアダプターまたは一意に対応するCDPページが必要です。",
        )
    }

    /// Returns true when the backend does not move the human's physical cursor or
    /// steal global foreground focus on a shared desktop.
    pub const fn is_non_interfering(self) -> bool {
        !matches!(self, Self::SendInput | Self::WaylandEi | Self::QuartzEvent)
    }

    /// Returns true when the backend is permitted in `STRICT_ISOLATED` mode on a shared desktop.
    pub const fn supports_strict_isolated(self) -> bool {
        matches!(
            self,
            Self::Win32Message
                | Self::UiAutomation
                | Self::Cdp
                | Self::AppAdapter
                | Self::AtSpi2
                | Self::MacAx
                | Self::VirtualDisplayInput
        )
    }

    /// Returns true when the backend operates inside or seamlessly alongside an isolated
    /// virtual display (e.g. Linux Xvfb / Xephyr / headless Wayland).
    pub const fn supports_virtual_display(self) -> bool {
        matches!(
            self,
            Self::VirtualDisplayInput
                | Self::Cdp
                | Self::AppAdapter
                | Self::AtSpi2
                | Self::X11SendEvent
        )
    }
}

/// Actions invoked directly on a UI Automation / DOM element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ElementAction {
    Invoke,
    SetValue { value: String },
    Toggle,
    Expand,
    Collapse,
    Scroll { vertical: i32, horizontal: i32 },
    Select,
}

/// Normalized input actions routed to a backend (FR-004).
///
/// Mouse coordinates are in window **client** pixels (physical) unless
/// otherwise specified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InputAction {
    Move {
        x: i32,
        y: i32,
    },
    Click {
        x: i32,
        y: i32,
        button: MouseButton,
    },
    DoubleClick {
        x: i32,
        y: i32,
        button: MouseButton,
    },
    MouseDown {
        x: i32,
        y: i32,
        button: MouseButton,
    },
    MouseUp {
        x: i32,
        y: i32,
        button: MouseButton,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: MouseButton,
        steps: u32,
    },
    Scroll {
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
    },
    TypeText {
        text: String,
        #[serde(default)]
        sensitive: bool,
    },
    PressKey {
        key: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    InvokeElement {
        element_id: String,
        element_action: ElementAction,
    },
}

impl InputAction {
    /// Validate both endpoints before preparing a capture or sending any part of a gesture.
    pub fn validate_client_points(&self, window: &WindowInfo) -> Result<(), CoreError> {
        let rect = window.client_rect;
        let inside =
            |x: i32, y: i32| (0..rect.width()).contains(&x) && (0..rect.height()).contains(&y);
        let valid = match *self {
            Self::Move { x, y }
            | Self::Click { x, y, .. }
            | Self::DoubleClick { x, y, .. }
            | Self::MouseDown { x, y, .. }
            | Self::MouseUp { x, y, .. }
            | Self::Scroll { x, y, .. } => inside(x, y),
            Self::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                ..
            } => inside(from_x, from_y) && inside(to_x, to_y),
            _ => true,
        };
        if valid {
            Ok(())
        } else {
            Err(CoreError::InvalidCoordinate {
                reason:
                    "Outside the client area. No input sent. / 操作領域外のため入力しませんでした。"
                        .into(),
            })
        }
    }

    pub(crate) fn clipboard_op(&self, held: &[String]) -> Option<AllowedOp> {
        let (key, modifiers): (&str, &[String]) = match self {
            Self::PressKey { key, modifiers } => (key, modifiers),
            Self::KeyDown { key } => (key, &[]),
            _ => return None,
        };
        let has = |names: &[&str]| {
            modifiers
                .iter()
                .chain(held)
                .any(|m| names.iter().any(|name| m.trim().eq_ignore_ascii_case(name)))
        };
        let ctrl = has(&["ctrl", "control", "meta", "cmd", "command", "super", "win"]);
        let shift = has(&["shift"]);
        match key.trim().to_ascii_lowercase().as_str() {
            "c" | "x" | "insert" | "ins" if ctrl => Some(AllowedOp::ClipboardWrite),
            "v" if ctrl => Some(AllowedOp::ClipboardRead),
            "insert" | "ins" if shift => Some(AllowedOp::ClipboardRead),
            "delete" | "del" if shift => Some(AllowedOp::ClipboardWrite),
            _ => None,
        }
    }

    /// Namespaced element references belong to exactly one backend. A stale reference
    /// must never be reinterpreted as a selector by a different application.
    pub fn element_backend(&self) -> Option<BackendKind> {
        let Self::InvokeElement { element_id, .. } = self else {
            return None;
        };
        match element_id.split_once(':')?.0 {
            "uia" | "aid" | "name" => Some(BackendKind::UiAutomation),
            "atspi" => Some(BackendKind::AtSpi2),
            "macax" => Some(BackendKind::MacAx),
            "ax" | "dom" | "cdp" => Some(BackendKind::Cdp),
            "adapter" => Some(BackendKind::AppAdapter),
            _ => None,
        }
    }

    pub fn required_op(&self) -> AllowedOp {
        match self {
            Self::Move { .. } => AllowedOp::Move,
            Self::Click { .. } => AllowedOp::Click,
            Self::DoubleClick { .. } => AllowedOp::DoubleClick,
            Self::MouseDown { .. } | Self::MouseUp { .. } => AllowedOp::MouseDownUp,
            Self::Drag { .. } => AllowedOp::Drag,
            Self::Scroll { .. } => AllowedOp::Scroll,
            Self::TypeText { .. } => AllowedOp::TypeText,
            Self::PressKey { modifiers, .. } if !modifiers.is_empty() => AllowedOp::KeyCombo,
            Self::PressKey { .. } | Self::KeyDown { .. } | Self::KeyUp { .. } => {
                AllowedOp::PressKey
            }
            Self::InvokeElement { .. } => AllowedOp::InvokeElement,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::Click { .. } => "click",
            Self::DoubleClick { .. } => "double_click",
            Self::MouseDown { .. } => "mouse_down",
            Self::MouseUp { .. } => "mouse_up",
            Self::Drag { .. } => "drag",
            Self::Scroll { .. } => "scroll",
            Self::TypeText { .. } => "type_text",
            Self::PressKey { .. } => "press_key",
            Self::KeyDown { .. } => "key_down",
            Self::KeyUp { .. } => "key_up",
            Self::InvokeElement { .. } => "invoke_element",
        }
    }
}

/// Capabilities exposed by a backend for a specific window (FR-005).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub kind: BackendKind,
    pub supported_ops: Vec<AllowedOp>,
    pub non_interfering: bool,
    pub supports_unicode_text: bool,
    pub supports_background_window: bool,
    pub notes: Vec<String>,
}

impl BackendCapabilities {
    /// Whether this capability descriptor is eligible under `STRICT_ISOLATED`.
    pub const fn supports_strict_isolated(&self) -> bool {
        self.non_interfering && self.kind.supports_strict_isolated()
    }

    /// Whether this capability descriptor supports isolated virtual display execution.
    pub const fn supports_virtual_display(&self) -> bool {
        self.kind.supports_virtual_display()
    }
}

/// Side-effect report produced after an attempted execution (FR-005 / FR-006).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SideEffectReport {
    pub moved_physical_cursor: bool,
    pub changed_foreground_window: bool,
    pub modified_clipboard: bool,
    pub dispatched_to_target: bool,
    /// True if the action may have already taken effect in the target app.
    /// The selector MUST NOT retry on a fallback backend when this is true (FR-006).
    pub may_have_executed: bool,
    /// Optional diagnostic warning when the target app itself self-activated / stole foreground
    /// focus (e.g. UWP/XAML `InvokePattern::Invoke()`), reported honestly without OS focus hacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_warning: Option<String>,
}

/// Distinguishes event-dispatch success from verified UI/pixel state change (FR-012).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VerificationStatus {
    Verified { evidence: String },
    Unverified { reason: String },
    Failed { error: String },
    Denied { reason: String },
}

/// Complete outcome of executing an input action through a backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionOutcome {
    pub backend: BackendKind,
    pub dispatched: bool,
    pub verification: VerificationStatus,
    pub side_effects: SideEffectReport,
    pub latency_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<ImageDiffResult>,
}

/// Cooperative cancellation point, including emergency stop and ownership changes.
pub type DispatchCheck<'a> = dyn Fn() -> Result<(), CoreError> + 'a;

/// Press a chord incrementally and unwind only keys that were sent. Cancellation
/// and errors must never prevent the best-effort releases in reverse order.
pub fn dispatch_chord<K: Copy>(
    modifiers: &[K],
    main: K,
    check: &DispatchCheck<'_>,
    mut send: impl FnMut(bool, K) -> Result<(), CoreError>,
) -> Result<(), CoreError> {
    let mut held = Vec::with_capacity(modifiers.len() + 1);
    let mut result = Ok(());
    for &key in modifiers.iter().chain(std::iter::once(&main)) {
        if let Err(err) = check().and_then(|()| send(true, key)) {
            result = Err(err);
            break;
        }
        held.push(key);
    }
    for key in held.into_iter().rev() {
        result = result.and(send(false, key));
    }
    result
}

/// Common interface implemented by every input backend (FR-005).
pub trait InputBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities;

    /// Cheap kind filter, before platform capability probes such as accessibility bus discovery.
    fn supports_action_kind(&self, _action: &InputAction) -> bool {
        true
    }

    fn is_compatible(&self, window: &WindowInfo, action: &InputAction) -> bool {
        let caps = self.capabilities(window);
        caps.supported_ops.contains(&action.required_op())
    }

    /// Reuse a probe within one selection only. Preserve custom compatibility checks.
    fn matches_capabilities(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        _caps: &BackendCapabilities,
    ) -> bool {
        self.is_compatible(window, action)
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError>;

    /// Multi-step backends check again between sends. Only report NoCompatibleBackend
    /// when no input was sent. Other errors are terminal even on legacy backends.
    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        self.execute(window, action)
    }

    fn verify(
        &self,
        _window: &WindowInfo,
        _action: &InputAction,
        before: Option<&UiSnapshotDigest>,
        after: Option<&UiSnapshotDigest>,
    ) -> VerificationStatus {
        match (before, after) {
            (Some(b), Some(a)) => {
                if b.ui_element_summary_hash.is_some()
                    && b.ui_element_summary_hash != a.ui_element_summary_hash
                {
                    VerificationStatus::Verified {
                        evidence: "ui_tree_changed".into(),
                    }
                } else if b.pixel_digest.is_some() && b.pixel_digest != a.pixel_digest {
                    VerificationStatus::Verified {
                        evidence: "pixel_buffer_changed".into(),
                    }
                } else if b.window_title != a.window_title {
                    VerificationStatus::Verified {
                        evidence: "window_title_changed".into(),
                    }
                } else {
                    VerificationStatus::Unverified {
                        reason: "no observable UI or pixel change detected".into(),
                    }
                }
            }
            _ => VerificationStatus::Unverified {
                reason: "pre/post state snapshot unavailable".into(),
            },
        }
    }
}

/// Auto-selects the best backend and handles safe fallback (FR-006).
pub struct BackendSelector;

impl BackendSelector {
    /// Orders candidate backends for `(mode, window, action)`.
    ///
    /// - Strictly filters out interfering backends (`SendInput`, etc.) in `StrictIsolated` mode.
    /// - Prefers `UiAutomation` for `InvokeElement`, and non-interfering backends first.
    pub fn select_candidates<'a>(
        backends: &'a [Box<dyn InputBackend>],
        mode: OperationMode,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Vec<&'a dyn InputBackend> {
        let mut eligible: Vec<&dyn InputBackend> = backends
            .iter()
            .map(|b| b.as_ref())
            .filter(|b| {
                if !b.supports_action_kind(action)
                    || action
                        .element_backend()
                        .is_some_and(|kind| kind != b.kind())
                {
                    return false;
                }
                let caps = b.capabilities(window);
                if caps.kind != b.kind()
                    || (mode.forbids_fallback_to_interfering()
                        && (!caps.supports_strict_isolated()
                            || caps
                                .kind
                                .strict_input_denial(window, action.required_op())
                                .is_some()))
                {
                    return false;
                }
                b.matches_capabilities(window, action, &caps)
            })
            .collect();

        eligible.sort_by_key(|b| Self::priority(b.kind(), action));
        eligible
    }

    fn priority(kind: BackendKind, action: &InputAction) -> u8 {
        match action {
            InputAction::InvokeElement { .. } => match kind {
                BackendKind::UiAutomation | BackendKind::AtSpi2 | BackendKind::MacAx => 0,
                BackendKind::Cdp => 1,
                BackendKind::AppAdapter => 2,
                BackendKind::Win32Message
                | BackendKind::X11SendEvent
                | BackendKind::VirtualDisplayInput => 3,
                BackendKind::SendInput | BackendKind::WaylandEi | BackendKind::QuartzEvent => 99,
            },
            _ => match kind {
                BackendKind::AppAdapter => 0,
                BackendKind::Cdp => 1,
                BackendKind::VirtualDisplayInput => 2,
                BackendKind::Win32Message | BackendKind::X11SendEvent => 3,
                BackendKind::UiAutomation | BackendKind::AtSpi2 | BackendKind::MacAx => 4,
                BackendKind::SendInput | BackendKind::WaylandEi | BackendKind::QuartzEvent => 99,
            },
        }
    }

    /// Executes `action` using the ordered candidate backends.
    ///
    /// Enforces FR-006:
    /// 1. Never silently falls back to an interfering backend in `StrictIsolated` mode.
    /// 2. If a backend fails or returns `Failed` with `side_effects.may_have_executed == true`,
    ///    stops immediately instead of retrying on another backend (preventing double execution).
    pub fn execute_with_fallback(
        backends: &[Box<dyn InputBackend>],
        mode: OperationMode,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        Self::execute_checked(backends, mode, window, action, &|| Ok(()))
    }

    pub fn execute_checked(
        backends: &[Box<dyn InputBackend>],
        mode: OperationMode,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        Self::execute_checked_on(backends, mode, window, action, check, None)
    }

    pub fn execute_checked_on(
        backends: &[Box<dyn InputBackend>],
        mode: OperationMode,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
        required_backend: Option<BackendKind>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        let mut candidates = Self::select_candidates(backends, mode, window, action);
        if let Some(kind) = required_backend {
            candidates.retain(|backend| backend.kind() == kind);
        }
        if candidates.is_empty() {
            if mode.forbids_fallback_to_interfering() {
                if let Some(reason) = backends.iter().find_map(|b| {
                    if !b.supports_action_kind(action)
                        || required_backend.is_some_and(|kind| kind != b.kind())
                        || action
                            .element_backend()
                            .is_some_and(|kind| kind != b.kind())
                    {
                        return None;
                    }
                    b.kind().strict_input_denial(window, action.required_op())
                }) {
                    return Err(CoreError::NoCompatibleBackend {
                        reason: reason.into(),
                    });
                }
            }
            return Err(CoreError::NoCompatibleBackend {
                reason: format!(
                    "no backend supports '{}' for '{}' in {:?} mode without forbidden interference",
                    action.name(),
                    window.app_name,
                    mode
                ),
            });
        }

        let mut last_outcome: Option<ExecutionOutcome> = None;
        let mut last_err: Option<CoreError> = None;

        for backend in candidates {
            check()?;
            // Once a backend has control, cancellation may arrive between two sends.
            // Preserve preflight errors above, but never invite a retry of a partial gesture.
            let during_dispatch = || {
                check().map_err(|_| CoreError::DeliveryUncertain {
                    backend: format!("{:?}", backend.kind()),
                })
            };
            match backend.execute_checked(window, action, &during_dispatch) {
                Ok(outcome) => {
                    if outcome.dispatched
                        || outcome.side_effects.may_have_executed
                        || outcome.side_effects.dispatched_to_target
                        || matches!(outcome.verification, VerificationStatus::Denied { .. })
                    {
                        return Ok(outcome);
                    }
                    last_outcome = Some(outcome);
                }
                Err(err @ CoreError::NoCompatibleBackend { .. }) => last_err = Some(err),
                Err(CoreError::BackendExecutionFailed { .. } | CoreError::IoError { .. }) => {
                    return Err(CoreError::DeliveryUncertain {
                        backend: format!("{:?}", backend.kind()),
                    });
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(outcome) = last_outcome {
            Ok(outcome)
        } else {
            Err(last_err.unwrap_or_else(|| CoreError::NoCompatibleBackend {
                reason: "all candidate backends failed".into(),
            }))
        }
    }
}
