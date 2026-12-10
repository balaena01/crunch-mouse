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

/// Common interface implemented by every input backend (FR-005).
pub trait InputBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities;

    fn is_compatible(&self, window: &WindowInfo, action: &InputAction) -> bool {
        let caps = self.capabilities(window);
        caps.supported_ops.contains(&action.required_op())
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError>;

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
                let caps = b.capabilities(window);
                if mode.forbids_fallback_to_interfering() && !caps.non_interfering {
                    return false;
                }
                b.is_compatible(window, action)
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
        let candidates = Self::select_candidates(backends, mode, window, action);
        if candidates.is_empty() {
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
            match backend.execute(window, action) {
                Ok(outcome) => {
                    let succeeded_dispatch = outcome.dispatched
                        && !matches!(
                            outcome.verification,
                            VerificationStatus::Failed { .. } | VerificationStatus::Denied { .. }
                        );
                    if succeeded_dispatch {
                        return Ok(outcome);
                    }
                    // Prevent double execution if the action may already have executed.
                    if outcome.side_effects.may_have_executed {
                        return Ok(outcome);
                    }
                    last_outcome = Some(outcome);
                }
                Err(err) => {
                    last_err = Some(err);
                }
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
