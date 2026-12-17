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
    ChildWindowFromPointEx, EnumChildWindows, GetWindowThreadProcessId, IsChild, IsWindow,
    PostMessageW, SendMessageTimeoutW, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, SMTO_ABORTIFHUNG,
    WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

const MK_LBUTTON: usize = 0x0001;
const MK_RBUTTON: usize = 0x0002;
const MK_MBUTTON: usize = 0x0010;

// Win32 Edit / RichEdit messages used for non-interfering Ctrl shortcuts without stealing focus.
const EM_SETSEL: u32 = 0x00B1;
const WM_UNDO: u32 = 0x0304;
const EM_REDO: u32 = 0x0454; // WM_USER (0x0400) + 84 (RichEdit / RichEditD2DPT)

use crate::window_discovery::{
    get_foreground_hwnd, get_window_class_name, u64_to_hwnd,
};

// A child HWND can be reparented or reused between events in a gesture.
struct MessageTarget {
    root: HWND,
    pid: u32,
}

impl MessageTarget {
    fn pid_of(hwnd: HWND) -> u32 {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        pid
    }

    fn validate(&self, hwnd: HWND) -> Result<(), CoreError> {
        if self.pid == 0
            || Self::pid_of(self.root) != self.pid
            || (hwnd != self.root
                && (Self::pid_of(hwnd) != self.pid
                    || !unsafe { IsChild(self.root, hwnd) }.as_bool()))
        {
            return Err(CoreError::TargetMismatch);
        }
        Ok(())
    }

    fn post(&self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Result<(), CoreError> {
        self.validate(hwnd)?;
        unsafe { PostMessageW(hwnd, msg, wparam, lparam) }.map_err(|e| {
            CoreError::BackendExecutionFailed {
                backend: "win32_message".into(),
                message: format!("PostMessageW(0x{msg:x}) failed: {e}"),
            }
        })
    }

    fn send_msg_timeout(
        &self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<usize> {
        self.validate(hwnd).ok()?;
        let mut res = 0usize;
        let r = unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                wparam,
                lparam,
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut res),
            )
        };
        if r.0 != 0 {
            Some(res)
        } else {
            None
        }
    }

    fn send_sync_ping(&self, hwnd: HWND) -> bool {
        self.send_msg_timeout(hwnd, 0, WPARAM(0), LPARAM(0))
            .is_some()
    }
}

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
    ) -> Result<(HWND, i32, i32, i32, i32), CoreError> {
        let mut screen_pt = POINT {
            x: client_x,
            y: client_y,
        };
        if !unsafe { ClientToScreen(root_hwnd, &mut screen_pt) }.as_bool() {
            return Err(CoreError::TargetMismatch);
        }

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
                return Err(CoreError::TargetMismatch);
            }
            current = child;
            local_pt = next_local;
        }
        Ok((current, local_pt.x, local_pt.y, screen_pt.x, screen_pt.y))
    }

    /// Returns true if the window class represents a standard Win32 `Edit`, `RichEdit*`
    /// (including Windows 11 Notepad's `RichEditD2DPT`), or `Scintilla` text editor control.
    fn is_text_edit_class(class_name: &str) -> bool {
        let cls = class_name.to_ascii_lowercase();
        cls == "edit" || cls.contains("richedit") || cls.contains("scintilla")
    }

    /// Finds the best child HWND for `WM_CHAR` / keyboard messages (prefers an `Edit` / `RichEdit` child).
    fn resolve_text_target(root_hwnd: HWND) -> Result<HWND, CoreError> {
        let root_class = get_window_class_name(root_hwnd);
        if Self::is_text_edit_class(&root_class) || root_class.to_ascii_lowercase().contains("edit")
        {
            return Ok(root_hwnd);
        }
        let mut children: Vec<HWND> = Vec::new();
        let ptr = &mut children as *mut Vec<HWND>;
        unsafe {
            let _ = EnumChildWindows(root_hwnd, Some(enum_child_proc), LPARAM(ptr as isize));
        }
        let mut editors = children
            .into_iter()
            .filter(|&child| Self::is_text_edit_class(&get_window_class_name(child)));
        let target = editors.next().unwrap_or(root_hwnd);
        if editors.next().is_some() {
            return Err(CoreError::TargetMismatch);
        }
        Ok(target)
    }

    #[inline]
    fn make_lparam(x: i32, y: i32) -> Result<LPARAM, CoreError> {
        if i16::try_from(x).is_err() || i16::try_from(y).is_err() {
            return Err(CoreError::InvalidCoordinate {
                reason: "Message coordinates exceed the signed 16-bit range / 座標がメッセージの表現範囲を超えています".into(),
            });
        }
        let low = (x as i16) as u16 as usize;
        let high = ((y as i16) as u16 as usize) << 16;
        Ok(LPARAM((low | high) as isize))
    }

    #[inline]
    fn button_messages(button: MouseButton) -> (u32, u32, u32, usize) {
        match button {
            MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON),
            MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON),
            MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, MK_MBUTTON),
        }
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
        Self::release_checked(
            hwnd_raw,
            MessageTarget::pid_of(hwnd),
            client_x,
            client_y,
            buttons,
            keys,
        );
    }

    pub(crate) fn release_checked(
        hwnd_raw: u64,
        pid: u32,
        client_x: i32,
        client_y: i32,
        buttons: &[MouseButton],
        keys: &[String],
    ) {
        let hwnd = u64_to_hwnd(hwnd_raw);
        let channel = MessageTarget { root: hwnd, pid };
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            return;
        }
        if !buttons.is_empty() {
            if let Ok((target, cx, cy, _, _)) =
                Self::resolve_target_at_client_point(hwnd, client_x, client_y)
            {
                if let Ok(lp) = Self::make_lparam(cx, cy) {
                    for &btn in buttons {
                        let (_, up_msg, _, _) = Self::button_messages(btn);
                        let _ = channel.post(target, up_msg, WPARAM(0), lp);
                    }
                }
            }
        }
        if keys.is_empty() {
            return;
        }
        let Ok(key_target) = Self::resolve_text_target(hwnd) else {
            return;
        };
        for k in keys {
            if let Some(vk) = Self::parse_virtual_key(k) {
                let _ = channel.post(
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
        let hwnd = u64_to_hwnd(window.hwnd);
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err(CoreError::WindowNotFound {
                window_id: window.window_id,
            });
        }

        let channel = MessageTarget {
            root: hwnd,
            pid: window.pid,
        };
        let check = || {
            check()?;
            channel.validate(hwnd)
        };
        check()?;
        let before_fg = get_foreground_hwnd();

        let mut custom_verification: Option<VerificationStatus> = None;

        let dispatched = match action {
            InputAction::Move { x, y } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                channel.post(target, WM_MOUSEMOVE, WPARAM(0), Self::make_lparam(cx, cy)?)?;
                true
            }
            InputAction::Click { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                let lp = Self::make_lparam(cx, cy)?;
                let (down, up, _, mk) = Self::button_messages(*button);
                channel.post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                check()?;
                channel.post(target, down, WPARAM(mk), lp)?;
                channel.post(target, up, WPARAM(0), lp)?;
                let _ = channel.send_sync_ping(target);
                true
            }
            InputAction::DoubleClick { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                let lp = Self::make_lparam(cx, cy)?;
                let (down, up, dbl, mk) = Self::button_messages(*button);
                channel.post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                check()?;
                channel.post(target, down, WPARAM(mk), lp)?;
                channel.post(target, up, WPARAM(0), lp)?;
                check()?;
                channel.post(target, dbl, WPARAM(mk), lp)?;
                channel.post(target, up, WPARAM(0), lp)?;
                let _ = channel.send_sync_ping(target);
                true
            }
            InputAction::MouseDown { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                let lp = Self::make_lparam(cx, cy)?;
                let (down, _, _, mk) = Self::button_messages(*button);
                channel.post(target, WM_MOUSEMOVE, WPARAM(0), lp)?;
                check()?;
                channel.post(target, down, WPARAM(mk), lp)?;
                true
            }
            InputAction::MouseUp { x, y, button } => {
                let (target, cx, cy, _, _) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                let lp = Self::make_lparam(cx, cy)?;
                let (_, up, _, _) = Self::button_messages(*button);
                channel.post(target, up, WPARAM(0), lp)?;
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
                    Self::resolve_target_at_client_point(hwnd, *from_x, *from_y)?;
                let dx = *to_x - *from_x;
                let dy = *to_y - *from_y;
                Self::make_lparam(start_cx.saturating_add(dx), start_cy.saturating_add(dy))?;
                let (down, up, _, mk) = Self::button_messages(*button);

                channel.post(
                    target,
                    WM_MOUSEMOVE,
                    WPARAM(0),
                    Self::make_lparam(start_cx, start_cy)?,
                )?;
                check()?;
                channel.post(
                    target,
                    down,
                    WPARAM(mk),
                    Self::make_lparam(start_cx, start_cy)?,
                )?;
                let mut last = Self::make_lparam(start_cx, start_cy)?;
                let motion = (1..=steps).try_for_each(|step| {
                    check()?;
                    let frac = f64::from(step) / f64::from(steps);
                    let cur_x = start_cx + (f64::from(dx) * frac).round() as i32;
                    let cur_y = start_cy + (f64::from(dy) * frac).round() as i32;
                    let lp = Self::make_lparam(cur_x, cur_y)?;
                    channel.post(target, WM_MOUSEMOVE, WPARAM(mk), lp)?;
                    last = lp;
                    std::thread::sleep(Duration::from_millis(2));
                    Ok(())
                });
                motion.and(channel.post(target, up, WPARAM(0), last))?;
                let _ = channel.send_sync_ping(target);
                true
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (target, _, _, sx, sy) = Self::resolve_target_at_client_point(hwnd, *x, *y)?;
                let lp = Self::make_lparam(sx, sy)?;
                if *delta_y != 0 {
                    let wp =
                        WPARAM(((((*delta_y).clamp(-32768, 32767) as i16) as u16) as usize) << 16);
                    channel.post(target, WM_MOUSEWHEEL, wp, lp)?;
                }
                if *delta_x != 0 {
                    check()?;
                    let wp =
                        WPARAM(((((*delta_x).clamp(-32768, 32767) as i16) as u16) as usize) << 16);
                    channel.post(target, WM_MOUSEHWHEEL, wp, lp)?;
                }
                let _ = channel.send_sync_ping(target);
                true
            }
            InputAction::TypeText { text, .. } => {
                let target = Self::resolve_text_target(hwnd)?;
                channel.validate(target)?;
                check()?;
                // Convert \r\n, \n, \r into VK_RETURN and \t into VK_TAB so Edit / RichEditD2DPT
                // controls reliably insert newlines & tabs while keeping all UTF-16 BMP & surrogate pairs intact.
                let units: Vec<u16> = text.encode_utf16().collect();
                let mut i = 0usize;
                while i < units.len() {
                    let cu = units[i];
                    if !(0xdc00..=0xdfff).contains(&cu) {
                        check()?;
                    }
                    if cu == u16::from(b'\r') || cu == u16::from(b'\n') {
                        if cu == u16::from(b'\r')
                            && i + 1 < units.len()
                            && units[i + 1] == u16::from(b'\n')
                        {
                            i += 1;
                        }
                        channel.post(
                            target,
                            WM_KEYDOWN,
                            WPARAM(usize::from(VK_RETURN.0)),
                            Self::key_lparam(VK_RETURN, false),
                        )?;
                        channel.post(
                            target,
                            WM_KEYUP,
                            WPARAM(usize::from(VK_RETURN.0)),
                            Self::key_lparam(VK_RETURN, true),
                        )?;
                        // Allow the target message loop to run TranslateMessage(VK_RETURN) -> WM_CHAR('\r')
                        // before subsequent WM_CHAR messages are queued behind it.
                        std::thread::sleep(Duration::from_millis(15));
                        let _ = channel.send_sync_ping(target);
                    } else if cu == u16::from(b'\t') {
                        channel.post(
                            target,
                            WM_KEYDOWN,
                            WPARAM(usize::from(VK_TAB.0)),
                            Self::key_lparam(VK_TAB, false),
                        )?;
                        channel.post(
                            target,
                            WM_KEYUP,
                            WPARAM(usize::from(VK_TAB.0)),
                            Self::key_lparam(VK_TAB, true),
                        )?;
                        std::thread::sleep(Duration::from_millis(15));
                        let _ = channel.send_sync_ping(target);
                    } else {
                        channel.post(target, WM_CHAR, WPARAM(usize::from(cu)), LPARAM(1))?;
                    }
                    i += 1;
                }
                let _ = channel.send_sync_ping(target);
                true
            }
            InputAction::PressKey { key, modifiers } => {
                let target = Self::resolve_text_target(hwnd)?;
                channel.validate(target)?;
                check()?;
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

                let target_class = get_window_class_name(target);
                let is_edit = Self::is_text_edit_class(&target_class);
                let is_ctrl_only = !mod_vks.is_empty() && mod_vks.iter().all(|v| *v == VK_CONTROL);
                let has_ctrl = mod_vks.contains(&VK_CONTROL);

                let post_chord = || {
                    crunch_mouse_core::backend::dispatch_chord(
                        &mod_vks,
                        main_vk,
                        &check,
                        |down, vk| {
                            channel.post(
                                target,
                                if down { WM_KEYDOWN } else { WM_KEYUP },
                                WPARAM(usize::from(vk.0)),
                                Self::key_lparam(vk, !down),
                            )
                        },
                    )
                };

                if is_edit && is_ctrl_only {
                    match main_vk.0 as u8 {
                        b'A' => {
                            let ok = channel
                                .send_msg_timeout(target, EM_SETSEL, WPARAM(0), LPARAM(-1))
                                .is_some();
                            if !ok {
                                return Err(CoreError::DeliveryUncertain {
                                    backend: "win32_message".into(),
                                });
                            }
                            // EM_GETSEL returns packed offsets, or -1 if either offset exceeds 16 bits.
                            let length =
                                channel.send_msg_timeout(target, 0x000E, WPARAM(0), LPARAM(0));
                            let range =
                                channel.send_msg_timeout(target, 0x00B0, WPARAM(0), LPARAM(0));
                            custom_verification = Some(match (length, range) {
                                (Some(n), Some(r)) if n <= 65535 && r == (n << 16) => {
                                    VerificationStatus::Verified {
                                        evidence: "win32_edit_em_setsel_all".into(),
                                    }
                                }
                                _ => VerificationStatus::Unverified {
                                    reason: "Selection requested / 全選択を要求しました".into(),
                                },
                            });
                            true
                        }
                        b'Z' => {
                            let res =
                                channel.send_msg_timeout(target, WM_UNDO, WPARAM(0), LPARAM(0));
                            custom_verification = Some(match res {
                                Some(v) if v != 0 => VerificationStatus::Verified {
                                    evidence: "win32_edit_wm_undo".into(),
                                },
                                Some(_) => VerificationStatus::Unverified {
                                    reason: "WM_UNDO delivered to edit control (nothing to undo or ignored)".into(),
                                },
                                None => return Err(CoreError::DeliveryUncertain {
                                    backend: "win32_message".into(),
                                }),
                            });
                            res.is_some()
                        }
                        b'Y' => {
                            let res =
                                channel.send_msg_timeout(target, EM_REDO, WPARAM(0), LPARAM(0));
                            custom_verification = Some(match res {
                                Some(v) if v != 0 => VerificationStatus::Verified {
                                    evidence: "win32_richedit_em_redo".into(),
                                },
                                Some(_) => VerificationStatus::Unverified {
                                    reason: "EM_REDO delivered to edit control (RichEdit only; nothing to redo or unsupported on standard Edit)".into(),
                                },
                                None => return Err(CoreError::DeliveryUncertain {
                                    backend: "win32_message".into(),
                                }),
                            });
                            res.is_some()
                        }
                        b'C' | b'V' | b'X' => {
                            let key_upper = (main_vk.0 as u8) as char;
                            return Err(CoreError::PermissionDenied {
                                agent_id: "win32_message".into(),
                                operation: format!("press_key(Ctrl+{key_upper})"),
                                reason: format!(
                                    "clipboard shortcut Ctrl+{key_upper} is disabled in STRICT_ISOLATED (allow_clipboard: false) and suppressed so literal '{}' is not typed",
                                    key_upper.to_ascii_lowercase()
                                ),
                            });
                        }
                        _ if key.trim().len() == 1 => {
                            // Suppress unsupported single-character Ctrl+<char> combos on Edit/RichEdit
                            // so PostMessageW + TranslateMessage does NOT type a stray literal character.
                            let k = key.trim().to_ascii_uppercase();
                            custom_verification = Some(VerificationStatus::Unverified {
                                reason: format!(
                                    "Ctrl+{k} is not supported via non-interfering Win32 edit messages (supported: Ctrl+A via EM_SETSEL, Ctrl+Z via WM_UNDO, Ctrl+Y via EM_REDO); suppressed to avoid typing literal '{}' into '{}'",
                                    k.to_ascii_lowercase(),
                                    target_class
                                ),
                            });
                            false
                        }
                        _ => {
                            post_chord()?;
                            let _ = channel.send_sync_ping(target);
                            true
                        }
                    }
                } else if is_edit && has_ctrl && key.trim().len() == 1 {
                    let k = key.trim().to_ascii_uppercase();
                    custom_verification = Some(VerificationStatus::Unverified {
                        reason: format!(
                            "modifier combo with Ctrl+{k} is not supported via non-interfering Win32 edit messages (supported: Ctrl+A, Ctrl+Z, Ctrl+Y); suppressed to avoid typing literal '{}' into '{}'",
                            k.to_ascii_lowercase(),
                            target_class
                        ),
                    });
                    false
                } else {
                    post_chord()?;
                    let _ = channel.send_sync_ping(target);
                    true
                }
            }
            InputAction::KeyDown { key } => {
                let target = Self::resolve_text_target(hwnd)?;
                channel.validate(target)?;
                check()?;
                let vk = Self::parse_virtual_key(key).ok_or_else(|| {
                    CoreError::BackendExecutionFailed {
                        backend: "win32_message".into(),
                        message: format!("unknown key '{key}'"),
                    }
                })?;
                channel.post(
                    target,
                    WM_KEYDOWN,
                    WPARAM(usize::from(vk.0)),
                    Self::key_lparam(vk, false),
                )?;
                true
            }
            InputAction::KeyUp { key } => {
                let target = Self::resolve_text_target(hwnd)?;
                channel.validate(target)?;
                check()?;
                let vk = Self::parse_virtual_key(key).ok_or_else(|| {
                    CoreError::BackendExecutionFailed {
                        backend: "win32_message".into(),
                        message: format!("unknown key '{key}'"),
                    }
                })?;
                channel.post(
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

        let after_fg = get_foreground_hwnd();
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        Ok(ExecutionOutcome {
            backend: BackendKind::Win32Message,
            dispatched,
            // Distinguish event-dispatch success from verified UI change (FR-012).
            verification: custom_verification.unwrap_or_else(|| VerificationStatus::Unverified {
                reason: "Win32 message posted; state verification not yet run".into(),
            }),
            side_effects: SideEffectReport {
                // Non-interfering Win32Message never calls SendInput/SetCursorPos; concurrent
                // human mouse movement during dispatch must not be misattributed to the AI.
                moved_physical_cursor: false,
                changed_foreground_window: before_fg != after_fg,
                modified_clipboard: false,
                dispatched_to_target: dispatched,
                may_have_executed: dispatched,
                focus_warning: None,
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

#[cfg(test)]
#[test]
fn win32_message_coordinates_cannot_wrap_to_a_different_point() {
    for (x, y) in [(-32768, 32767), (0, 0), (32767, -32768)] {
        let packed = Win32MessageBackend::make_lparam(x, y).unwrap().0;
        assert_eq!(packed as i16 as i32, x);
        assert_eq!((packed >> 16) as i16 as i32, y);
    }
    for (x, y) in [(32768, 0), (0, -32769), (i32::MAX, i32::MIN)] {
        assert!(Win32MessageBackend::make_lparam(x, y).is_err());
    }
}
