#![cfg(target_os = "macos")]
//! Keyboard input delivered to one process with `CGEventPostToPid` (opt-in).
//!
//! Supported: `type_text` (Unicode strings, 20 UTF-16 units per event) and `press_key`
//! (with Shift / Control / Option / Command). Everything else is refused before any event is
//! sent, so the selector can try another backend:
//! - Mouse actions: a posted mouse event uses global screen coordinates and AppKit may
//!   activate the app, which would move focus away from the human.
//! - `key_down` / `key_up`: a held key could stay stuck in another app's state.
//!
//! Requirements, all checked before sending (see [`crate::event_filter::pid_post_gate`]):
//! `CRUNCH_MOUSE_MACOS_POST_TO_PID=1`, a running keyboard-capable event tap (so our own events
//! are recognised by their tag and never pause the agent), Accessibility trust, and the
//! assigned window being its app's `AXFocusedWindow`.
//!
//! STRICT_ISOLATED: the physical pointer never moves, no app is activated, the clipboard is
//! untouched, and a private event source keeps the human's held modifiers out of AI input.
//! If the app brings itself forward anyway, that is reported in the outcome.
use std::time::Instant;

use crunch_mouse_core::backend::dispatch_chord;
use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, DispatchCheck, ExecutionOutcome,
    InputAction, InputBackend, SideEffectReport, VerificationStatus, WindowInfo,
};

use crate::ax::MacAxBackend;
use crate::event_filter::{
    parse_chord, pid_post_gate, post_to_pid_enabled, text_chunks, ChordFlags, FIELD_SOURCE_USER_DATA,
    SELF_EVENT_TAG,
};
use crate::event_tap::human_event_tap;
use crate::ffi::{
    CGEventCreateKeyboardEvent, CGEventKeyboardSetUnicodeString, CGEventPostToPid, CGEventSetFlags,
    CGEventSetIntegerValueField, CGEventSourceCreate, CfOwned, K_CG_EVENT_SOURCE_STATE_PRIVATE,
};
use crate::window::get_frontmost_window_id;

fn pid_err(message: impl Into<String>) -> CoreError {
    CoreError::BackendExecutionFailed {
        backend: "quartz_post_to_pid".into(),
        message: message.into(),
    }
}

fn is_pid_action(action: &InputAction) -> bool {
    matches!(
        action,
        InputAction::TypeText { .. } | InputAction::PressKey { .. }
    )
}

pub struct MacPidKeyboardBackend {
    enabled: bool,
}

impl MacPidKeyboardBackend {
    pub fn from_env() -> Self {
        Self {
            enabled: post_to_pid_enabled(
                std::env::var("CRUNCH_MOUSE_MACOS_POST_TO_PID").ok().as_deref(),
            ),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn ready(&self) -> bool {
        self.enabled && human_event_tap().is_some() && MacAxBackend::is_trusted()
    }
}

impl InputBackend for MacPidKeyboardBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::QuartzPostToPid
    }

    fn supports_action_kind(&self, action: &InputAction) -> bool {
        self.enabled && is_pid_action(action)
    }

    fn is_compatible(&self, window: &WindowInfo, action: &InputAction) -> bool {
        is_pid_action(action)
            && self
                .capabilities(window)
                .supported_ops
                .contains(&action.required_op())
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let ready = self.ready();
        let notes = if ready {
            vec!["CGEventPostToPid keyboard input to the assigned window's process (type_text, press_key). Mouse input is not posted.".into()]
        } else if self.enabled {
            vec!["CGEventPostToPid needs Input Monitoring (for the event tap) and Accessibility.".into()]
        } else {
            vec!["CGEventPostToPid is off. Set CRUNCH_MOUSE_MACOS_POST_TO_PID=1 to enable keyboard input.".into()]
        };
        BackendCapabilities {
            kind: BackendKind::QuartzPostToPid,
            supported_ops: if ready {
                vec![AllowedOp::TypeText, AllowedOp::PressKey, AllowedOp::KeyCombo]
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
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        let start = Instant::now();
        let refuse = |reason: &str| CoreError::NoCompatibleBackend {
            reason: reason.to_string(),
        };
        pid_post_gate(
            self.enabled,
            human_event_tap().is_some(),
            || MacAxBackend::is_focused_window(window),
            action,
        )
        .map_err(|r| refuse(r.reason()))?;
        let chord = match action {
            InputAction::PressKey { key, modifiers } => {
                Some(parse_chord(key, modifiers).map_err(refuse)?)
            }
            _ => None,
        };
        let pid = i32::try_from(window.pid).map_err(|_| refuse("invalid target pid"))?;
        let source = CfOwned::from_owned(unsafe {
            CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE)
        })
        .ok_or_else(|| refuse("CGEventSourceCreate failed"))?;
        let foreground_before = get_frontmost_window_id();

        let post = |keycode: u16, down: bool, flags: u64, text: &[u16]| -> Result<(), CoreError> {
            let event = CfOwned::from_owned(unsafe {
                CGEventCreateKeyboardEvent(source.as_ptr(), keycode, down)
            })
            .ok_or_else(|| pid_err("CGEventCreateKeyboardEvent failed"))?;
            unsafe {
                CGEventSetFlags(event.as_ptr(), flags);
                CGEventSetIntegerValueField(event.as_ptr(), FIELD_SOURCE_USER_DATA, SELF_EVENT_TAG);
                if !text.is_empty() {
                    CGEventKeyboardSetUnicodeString(event.as_ptr(), text.len(), text.as_ptr());
                }
                CGEventPostToPid(pid, event.as_ptr());
            }
            Ok(())
        };

        let evidence = match (action, chord) {
            (InputAction::TypeText { text, .. }, _) => {
                for chunk in text_chunks(text) {
                    check()?;
                    post(0, true, 0, &chunk)?;
                    post(0, false, 0, &chunk)?;
                }
                "quartz_post_to_pid:type_text"
            }
            (_, Some((mods, main))) => {
                let mut flags = ChordFlags::default();
                dispatch_chord(&mods, main, check, |down, key| {
                    post(key.code, down, flags.apply(down, key), &[])
                })?;
                "quartz_post_to_pid:press_key"
            }
            _ => return Err(refuse("unsupported action")),
        };

        let changed_foreground_window = get_frontmost_window_id() != foreground_before;
        Ok(ExecutionOutcome {
            backend: BackendKind::QuartzPostToPid,
            dispatched: true,
            verification: VerificationStatus::Unverified {
                reason: evidence.into(),
            },
            side_effects: SideEffectReport {
                moved_physical_cursor: false,
                changed_foreground_window,
                modified_clipboard: false,
                dispatched_to_target: true,
                may_have_executed: true,
                focus_warning: changed_foreground_window.then(|| {
                    "The target app changed the foreground window after receiving keys. / キー受信後に対象アプリが前面の窓を変えました。".to_string()
                }),
            },
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            diff: None,
        })
    }
}
