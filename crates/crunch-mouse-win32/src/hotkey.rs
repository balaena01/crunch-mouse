use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{BOOL, HWND};
use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PostThreadMessageW, MSG, WM_HOTKEY, WM_QUIT,
};

const EMERGENCY_HOTKEY_ID: i32 = 0x434D; // 'CM'

#[derive(Debug, Clone, Copy)]
pub struct HotkeyConfig {
    pub modifiers: u32,
    pub vk: u32,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            modifiers: (MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT).0,
            vk: u32::from(VK_ESCAPE.0),
        }
    }
}

/// Global emergency-stop hotkey listener (FR-027).
///
/// Default binding: `Ctrl+Alt+Shift+Escape`. Blocks on `GetMessageW` (~0% idle CPU)
/// and flips the shared `emergency_flag` + invokes `on_trigger` immediately when pressed.
pub struct EmergencyStopHotkey {
    thread_id: u32,
    registered: bool,
    handle: Option<JoinHandle<()>>,
}

impl EmergencyStopHotkey {
    pub fn start<F>(config: HotkeyConfig, emergency_flag: Arc<AtomicBool>, on_trigger: F) -> Self
    where
        F: Fn(&str) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<(u32, bool)>();
        let handle = thread::Builder::new()
            .name("crunch-mouse-hotkey".into())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };
                let ok = unsafe {
                    RegisterHotKey(
                        HWND::default(),
                        EMERGENCY_HOTKEY_ID,
                        HOT_KEY_MODIFIERS(config.modifiers),
                        config.vk,
                    )
                }
                .is_ok();
                let _ = tx.send((tid, ok));
                if !ok {
                    return;
                }
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.as_bool() {
                    if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == EMERGENCY_HOTKEY_ID {
                        emergency_flag.store(true, Ordering::SeqCst);
                        on_trigger("global hotkey Ctrl+Alt+Shift+Escape");
                    }
                }
                let _ = unsafe { UnregisterHotKey(HWND::default(), EMERGENCY_HOTKEY_ID) };
            })
            .ok();

        let (thread_id, registered) = rx.recv().unwrap_or((0, false));
        Self {
            thread_id,
            registered,
            handle,
        }
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }
}

impl Drop for EmergencyStopHotkey {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            let _ = unsafe {
                PostThreadMessageW(
                    self.thread_id,
                    WM_QUIT,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                )
            };
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

static CTRL_C_SLOT: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
        if let Some(slot) = CTRL_C_SLOT.get() {
            if let Ok(guard) = slot.lock() {
                if let Some(ref flag) = *guard {
                    flag.store(true, Ordering::SeqCst);
                    return BOOL(1);
                }
            }
        }
    }
    BOOL(0)
}

/// Installs a Win32 console Ctrl+C / Ctrl+Break handler that sets `flag` cleanly.
pub fn install_ctrl_c_handler(flag: Arc<AtomicBool>) -> bool {
    let slot = CTRL_C_SLOT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(flag);
    }
    unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) }.is_ok()
}

/// Removes the previously installed Ctrl+C handler flag.
pub fn clear_ctrl_c_handler() {
    if let Some(slot) = CTRL_C_SLOT.get() {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
    }
    let _ = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), false) };
}
