use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ExecutionOutcome, InputAction,
    InputBackend, MouseButton, SideEffectReport, VerificationStatus, WindowInfo,
};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, VkKeyScanW, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE,
    VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6,
    VK_F7, VK_F8, VK_F9, VK_HOME, VK_INSERT, VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, EnumChildWindows, IsWindow, PostMessageW, SendMessageTimeoutW,
    CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, SMTO_ABORTIFHUNG, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
    WM_RBUTTONUP,
};

const MK_LBUTTON: usize = 0x0001;
const MK_RBUTTON: usize = 0x0002;
const MK_MBUTTON: usize = 0x0010;

use crate::window_discovery::{
    get_foreground_hwnd, get_physical_cursor_pos, get_window_class_name, u64_to_hwnd,
};

/// Non-interfering Win32 Message input backend (`PostMessageW` / `SendMessageTimeoutW`).
///
/// Never calls `SetCursorPos`, `SetForegroundWindow`, `SetFocus`, or `SendInput`.
#[derive(Debug, Default)]
pub struct Win32MessageBackend;

impl Win32MessageBackend {
    pub fn new() -> Self {
        Self
    }

    /// Resolves the deepest visible child window at `(client_x, client_y)` of `root_hwnd`
    /// and returns `(target_hwnd, target_client_x, target_client_y, screen_x, screen_y)`.
    fn resolve_target_at_client_point(
        root_hwnd: HWND,
        client_x: i32,
        client_y: i32,
    ) -> (HWND, i32, i32, i32, i32) {
        let mut screen_pt = POINT {
            x: client_x,
            y: client_y,
        };
        let _ = unsafe { ClientToScreen(root_hwnd, &mut screen_pt) };

        let mut current = root_hwnd;
        let mut local_pt = POINT {
            x: client_x,
            y: client_y,
        };
        for _ in 0..16 {
            let child = unsafe {
                ChildWindowFromPointEx(current, local_pt, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED)
            };
            if child.0.is_null() || child == current {
                break;
            }
            let mut next_local = screen_pt;
            if !unsafe { ScreenToClient(child, &mut next_local) }.as_bool() {
                break;
            }
            current = child;
            local_pt = next_local;
        }
        (current, local_pt.x, local_pt.y, screen_pt.x, screen_pt.y)
    }

    /// Finds the best child HWND for `WM_CHAR` / keyboard messages (prefers an `Edit` / `RichEdit` child).
    fn resolve_text_target(root_hwnd: HWND) -> HWND {
        let root_class = get_window_class_name(root_hwnd).to_ascii_lowercase();
        if root_class.contains("edit") {
            return root_hwnd;
        }
        let mut children: Vec<HWND> = Vec::new();
        let ptr = &mut children as *mut Vec<HWND>;
        unsafe {
            let _ = EnumChildWindows(root_hwnd, Some(enum_child_proc), LPARAM(ptr as isize));
        }
        for child in &children {
            let cls = get_window_class_name(*child).to_ascii_lowercase();
            if cls == "edit" || cls.contains("richedit") || cls.contains("scintilla") {
                return *child;
            }
        }
        root_hwnd
    }

    #[inline]
    fn make_lparam(x: i32, y: i32) -> LPARAM {
        let low = (x as i16) as u16 as usize;
        let high = ((y as i16) as u16 as usize) << 16;
        LPARAM((low | high) as isize)
    }

    #[inline]
    fn button_messages(button: MouseButton) -> (u32, u32, u32, usize) {
        match button {
            MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON),
            MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON),
            MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, MK_MBUTTON),
        }
    }

    fn post(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Result<(), CoreError> {
        unsafe { PostMessageW(hwnd, msg, wparam, lparam) }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "win32_message".into(),
                message: format!("PostMessageW(0x{msg:x}) failed: {e}"),
            }
        })
    }

    fn send_sync_ping(hwnd: HWND) -> bool {
        let mut res = 0usize;
        let r = unsafe {
            SendMessageTimeoutW(
                hwnd,
                0, // WM_NULL
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                200,
                Some(&mut res),
            )
        };
        r.0 != 0
    }

    fn key_lparam(vk: VIRTUAL_KEY, is_up: bool) -> LPARAM {
        let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } & 0xff;
        let mut bits: u32 = 1 | (scan << 16);
        if is_up {
            bits |= (1 << 30) | (1 << 31);
        }
        LPARAM(bits as isize)
    }

    pub fn parse_virtual_key(key: &str) -> Option<VIRTUAL_KEY> {
        let upper = key.trim().to_ascii_uppercase();
        let vk = match upper.as_str() {
            "ENTER" | "RETURN" => VK_RETURN,
            "ESC" | "ESCAPE" => VK_ESCAPE,
            "TAB" => VK_TAB,
            "BACKSPACE" | "BACK" => VK_BACK,
            "SPACE" | " " => VK_SPACE,
            "DELETE" | "DEL" => VK_DELETE,
            "INSERT" | "INS" => VK_INSERT,
            "HOME" => VK_HOME,
            "END" => VK_END,
            "PAGEUP" | "PGUP" => VK_PRIOR,
            "PAGEDOWN" | "PGDN" => VK_NEXT,
            "UP" | "ARROWUP" => VK_UP,
            "DOWN" | "ARROWDOWN" => VK_DOWN,
            "LEFT" | "ARROWLEFT" => VK_LEFT,
            "RIGHT" | "ARROWRIGHT" => VK_RIGHT,
            "CTRL" | "CONTROL" => VK_CONTROL,
            "ALT" | "MENU" => VK_MENU,
            "SHIFT" => VK_SHIFT,
            "F1" => VK_F1,
            "F2" => VK_F2,
            "F3" => VK_F3,
            "F4" => VK_F4,
            "F5" => VK_F5,
            "F6" => VK_F6,
            "F7" => VK_F7,
            "F8" => VK_F8,
            "F9" => VK_F9,
            "F10" => VK_F10,
            "F11" => VK_F11,
            "F12" => VK_F12,
            s if s.len() == 1 => {
                let ch = s.chars().next()?;
                if ch.is_ascii_alphanumeric() {
                    VIRTUAL_KEY(ch as u16)
                } else {
                    let scanned = unsafe { VkKeyScanW(ch as u16) };
                    if scanned == -1 {
                        return None;
                    }
                    VIRTUAL_KEY((scanned & 0xff) as u16)
                }
            }
            _ => return None,
        };
        Some(vk)
    }

    /// Dispatches release events for any held buttons/keys during emergency stop (FR-027).
    pub fn release_held_inputs(
        hwnd_raw: u64,
        client_x: i32,
        client_y: i32,
        buttons: &[MouseButton],
        keys: &[String],
    ) {
        let hwnd = u64_to_hwnd(hwnd_raw);
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            return;
        }
        let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, client_x, client_y);
        let lp = Self::make_lparam(cx, cy);
        for &btn in buttons {
            let (_, up_msg, _, _) = Self::button_messages(btn);
            let _ = Self::post(target, up_msg, WPARAM(0), lp);
        }
        let key_target = Self::resolve_text_target(hwnd);
        for k in keys {
            if let Some(vk) = Self::parse_virtual_key(k) {
                let _ = Self::post(
                    key_target,
                    WM_KEYUP,
                    WPARAM(usize::from(vk.0)),
                    Self::key_lparam(vk, true),
                );
            }
        }
    }
}

impl InputBackend for Win32MessageBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Win32Message
    }

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities {
        let mut notes = Vec::new();
        let lower = window.app_name.to_ascii_lowercase();
        if lower.contains("chrome") || lower.contains("msedge") || lower.contains("code.exe") {
            notes.push(
                "Chromium/Electron windows may ignore background WM_CHAR or require CDP for reliable DOM input".into(),
            );
        }
        if window.class_name.contains("ApplicationFrameWindow")
            || window.class_name.contains("WinUIDesktopWin32WindowClass")
        {
            notes.push(
                "WinUI 3 / UWP windows may route input via CoreWindow; prefer UI Automation where supported".into(),
            );
        }
        if window.is_elevated == Some(true) {
            notes.push(
                "Target process is elevated; UIPI blocks PostMessageW from non-elevated processes".into(),
            );
        }
        BackendCapabilities {
            kind: BackendKind::Win32Message,
            supported_ops: vec![
                AllowedOp::Move,
                AllowedOp::Click,
                AllowedOp::DoubleClick,
                AllowedOp::MouseDownUp,
                AllowedOp::Drag,
                AllowedOp::Scroll,
                AllowedOp::TypeText,
                AllowedOp::PressKey,
                AllowedOp::KeyCombo,
            ],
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
        let start = Instant::now();
        let hwnd = u64_to_hwnd(window.hwnd);
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err(CoreError::WindowNotFound {
                window_id: window.window_id,
            });
        }

        let before_cursor = get_physical_cursor_pos();
        let before_fg = get_foreground_hwnd();

        let dispatched = match action {
            InputAction::Move { x, y } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                Self::post(target, WM_MOUSEMOVE, WPARAM(0), Self::make_lparam(cx, cy))?;
                true
            }
            InputAction::Click { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                let lp = Self::make_lparam(cx, cy);
                let (down, up, _, mk) = Self::button_messages(*button);
                Self::post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                Self::post(target, down, WPARAM(mk), lp)?;
                Self::post(target, up, WPARAM(0), lp)?;
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::DoubleClick { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                let lp = Self::make_lparam(cx, cy);
                let (down, up, dbl, mk) = Self::button_messages(*button);
                Self::post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                Self::post(target, down, WPARAM(mk), lp)?;
                Self::post(target, up, WPARAM(0), lp)?;
                Self::post(target, dbl, WPARAM(mk), lp)?;
                Self::post(target, up, WPARAM(0), lp)?;
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::MouseDown { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                let lp = Self::make_lparam(cx, cy);
                let (down, _, _, mk) = Self::button_messages(*button);
                Self::post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                Self::post(target, down, WPARAM(mk), lp)?;
                true
            }
            InputAction::MouseUp { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                let lp = Self::make_lparam(cx, cy);
                let (_, up, _, _) = Self::button_messages(*button);
                Self::post(target, up, WPARAM(0), lp)?;
                true
            }
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
            } => {
                let steps = (*steps).clamp(2, 60);
                let (target, start_cx, start_cy, _, _) =
                    Self::resolve_target_at_client_point(hwnd, *from_x, *from_y);
                let dx = *to_x - *from_x;
                let dy = *to_y - *from_y;
                let (down, up, _, mk) = Self::button_messages(*button);

                Self::post(
                    target,
                    WM_MOUSEMOVE,
                    WPARAM(0),
                    Self::make_lparam(start_cx, start_cy),
                )?;
                Self::post(
                    target,
                    down,
                    WPARAM(mk),
                    Self::make_lparam(start_cx, start_cy),
                )?;
                for step in 1..=steps {
                    let frac = f64::from(step) / f64::from(steps);
                    let cur_x = start_cx + (f64::from(dx) * frac).round() as i32;
                    let cur_y = start_cy + (f64::from(dy) * frac).round() as i32;
                    Self::post(
                        target,
                        WM_MOUSEMOVE,
                        WPARAM(mk),
                        Self::make_lparam(cur_x, cur_y),
                    )?;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Self::post(
                    target,
                    up,
                    WPARAM(0),
                    Self::make_lparam(start_cx + dx, start_cy + dy),
                )?;
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (target, _, _, sx, sy) = Self::resolve_target_at_client_point(hwnd, *x, *y);
                let lp = Self::make_lparam(sx, sy);
                if *delta_y != 0 {
                    let wp = WPARAM(((((*delta_y).clamp(-32768, 32767) as i16) as u16) as usize) << 16);
                    Self::post(target, WM_MOUSEWHEEL, wp, lp)?;
                }
                if *delta_x != 0 {
                    let wp = WPARAM(((((*delta_x).clamp(-32768, 32767) as i16) as u16) as usize) << 16);
                    Self::post(target, WM_MOUSEHWHEEL, wp, lp)?;
                }
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::TypeText { text, .. } => {
                let target = Self::resolve_text_target(hwnd);
                for code_unit in text.encode_utf16() {
                    Self::post(target, WM_CHAR, WPARAM(usize::from(code_unit)), LPARAM(1))?;
                }
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::PressKey { key, modifiers } => {
                let target = Self::resolve_text_target(hwnd);
                let main_vk = Self::parse_virtual_key(key).ok_or_else(|| {
                    CoreError::BackendExecutionFailed {
                        backend: "win32_message".into(),
                        message: format!("unknown key '{key}'"),
                    }
                })?;
                let mut mod_vks = Vec::with_capacity(modifiers.len());
                for m in modifiers {
                    let vk = Self::parse_virtual_key(m).ok_or_else(|| {
                        CoreError::BackendExecutionFailed {
                            backend: "win32_message".into(),
                            message: format!("unknown modifier '{m}'"),
                        }
                    })?;
                    mod_vks.push(vk);
                }
                for vk in &mod_vks {
                    Self::post(
                        target,
                        WM_KEYDOWN,
                        WPARAM(usize::from(vk.0)),
                        Self::key_lparam(*vk, false),
                    )?;
                }
                Self::post(
                    target,
                    WM_KEYDOWN,
                    WPARAM(usize::from(main_vk.0)),
                    Self::key_lparam(main_vk, false),
                )?;
                Self::post(
                    target,
                    WM_KEYUP,
                    WPARAM(usize::from(main_vk.0)),
                    Self::key_lparam(main_vk, true),
                )?;
                for vk in mod_vks.iter().rev() {
                    Self::post(
                        target,
                        WM_KEYUP,
                        WPARAM(usize::from(vk.0)),
                        Self::key_lparam(*vk, true),
                    )?;
                }
                let _ = Self::send_sync_ping(target);
                true
            }
            InputAction::KeyDown { key } => {
                let target = Self::resolve_text_target(hwnd);
                let vk = Self::parse_virtual_key(key).ok_or_else(|| {
                    CoreError::BackendExecutionFailed {
                        backend: "win32_message".into(),
                        message: format!("unknown key '{key}'"),
                    }
                })?;
                Self::post(
                    target,
                    WM_KEYDOWN,
                    WPARAM(usize::from(vk.0)),
                    Self::key_lparam(vk, false),
                )?;
                true
            }
            InputAction::KeyUp { key } => {
                let target = Self::resolve_text_target(hwnd);
                let vk = Self::parse_virtual_key(key).ok_or_else(|| {
                    CoreError::BackendExecutionFailed {
                        backend: "win32_message".into(),
                        message: format!("unknown key '{key}'"),
                    }
                })?;
                Self::post(
                    target,
                    WM_KEYUP,
                    WPARAM(usize::from(vk.0)),
                    Self::key_lparam(vk, true),
                )?;
                true
            }
            InputAction::InvokeElement { .. } => {
                return Err(CoreError::NoCompatibleBackend {
                    reason: "win32_message does not support invoke_element".into(),
                });
            }
        };

        let after_cursor = get_physical_cursor_pos();
        let after_fg = get_foreground_hwnd();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::Win32Message,
            dispatched,
            // Distinguish event-dispatch success from verified UI change (FR-012).
            verification: VerificationStatus::Unverified {
                reason: "Win32 message posted; state verification not yet run".into(),
            },
            side_effects: SideEffectReport {
                moved_physical_cursor: before_cursor != after_cursor,
                changed_foreground_window: before_fg != after_fg,
                modified_clipboard: false,
                dispatched_to_target: dispatched,
                may_have_executed: dispatched,
            },
            latency_ms,
            diff: None,
        })
    }
}

unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    list.push(hwnd);
    BOOL(1)
}
