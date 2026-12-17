use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crunch_mouse_core::{
    AcquiredWindowTarget, EngineState, HumanActivitySample, PreemptionTransition, WindowId,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, IsWindow, WindowFromPoint, GA_ROOT};

use crate::window_discovery::{
    get_foreground_hwnd, get_physical_cursor_pos, hwnd_to_u64, resolve_window_id, u64_to_hwnd,
};

/// Pure physical keyboard virtual-key ranges polled via `GetAsyncKeyState`.
/// Explicitly excludes mouse buttons (`0x01..=0x06`), toggle/lock keys (`0x14` CapsLock,
/// `0x90..=0x91` NumLock/ScrollLock), IME control keys (`0x15..=0x1A`, `0x1C..=0x1F`), and
/// IME/DBE/OEM state keys (`0xE5..=0xFE`) such as Japanese MS-IME `0xF0` (`VK_DBE_ALPHANUMERIC`)
/// and `0xF3` (`VK_OEM_AUTO`), which stay reported as pressed (`0x8000`) even while idle.
const PHYSICAL_KEYBOARD_VK_RANGES: &[(i32, i32)] = &[
    (0x08, 0x09), // Backspace, Tab
    (0x0D, 0x0D), // Enter
    (0x10, 0x12), // Shift, Ctrl, Alt
    (0x1B, 0x1B), // Esc
    (0x20, 0x2E), // Space, Page/End/Home, Arrows, Select/Print/Execute/Snapshot, Ins/Del
    (0x30, 0x39), // 0-9
    (0x41, 0x5A), // A-Z
    (0x5B, 0x5D), // LWin, RWin, Apps
    (0x60, 0x87), // Numpad 0-9/operators, F1-F24
    (0xA0, 0xA5), // L/R Shift, Ctrl, Alt
    (0xBA, 0xC0), // OEM punctuation (;=,-./`)
    (0xDB, 0xDF), // OEM brackets/quotes ([\]')
    (0xE2, 0xE2), // OEM_102 (JIS backslash / IntlBackslash)
];

#[cfg(test)]
fn is_scanned_physical_keyboard_vk(vk: i32) -> bool {
    PHYSICAL_KEYBOARD_VK_RANGES
        .iter()
        .any(|&(start, end)| (start..=end).contains(&vk))
}

/// Returns true if any physical keyboard key in `PHYSICAL_KEYBOARD_VK_RANGES`
/// is currently pressed or was pressed since the last poll.
/// Always scans every range so transition bits (`0x0001`) are drained cleanly every poll.
fn is_any_keyboard_key_active() -> bool {
    let mut active = false;
    for &(start, end) in PHYSICAL_KEYBOARD_VK_RANGES {
        for vk in start..=end {
            if (unsafe { GetAsyncKeyState(vk) } as u16) & 0x8001 != 0 {
                active = true;
            }
        }
    }
    active
}

/// Returns true if any physical mouse button (`VK_LBUTTON`..`VK_XBUTTON2`)
/// is currently pressed or was pressed since the last poll.
fn is_any_mouse_button_active() -> bool {
    let mut active = false;
    for vk in [0x01i32, 0x02, 0x04, 0x05, 0x06] {
        if (unsafe { GetAsyncKeyState(vk) } as u16) & 0x8001 != 0 {
            active = true;
        }
    }
    active
}

/// Samples live human input state non-blockingly using `GetLastInputInfo`,
/// `GetForegroundWindow`, `GetCursorPos`, `GetAsyncKeyState`, and
/// `WindowFromPoint` -> `GetAncestor(GA_ROOT)` (never installs blocking input hooks, FR-018).
pub fn sample_human_activity() -> HumanActivitySample {
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let tick = if unsafe { GetLastInputInfo(&mut lii) }.as_bool() {
        lii.dwTime
    } else {
        0
    };
    let cursor_pos = get_physical_cursor_pos();
    let cursor_root_hwnd = unsafe {
        let hit = WindowFromPoint(POINT {
            x: cursor_pos.x,
            y: cursor_pos.y,
        });
        if hit.0.is_null() {
            0
        } else {
            let root = GetAncestor(hit, GA_ROOT);
            hwnd_to_u64(if root.0.is_null() { hit } else { root })
        }
    };
    let keyboard_active = Some(is_any_keyboard_key_active());
    let mouse_button_active = Some(is_any_mouse_button_active());
    HumanActivitySample {
        last_input_tick_ms: tick,
        foreground_hwnd: get_foreground_hwnd(),
        cursor_pos,
        cursor_root_hwnd,
        keyboard_active,
        mouse_button_active,
        sampled_at_ms: EngineState::now_ms(),
    }
}

/// Non-blocking background monitor that detects:
/// 1. Human intervention on AI-acquired windows -> auto-pause & auto-resume (FR-018)
/// 2. Target windows closing mid-operation -> automatic lock/cursor cleanup (FR-019)
pub struct HumanPriorityMonitor {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HumanPriorityMonitor {
    pub fn start<F>(
        state: Arc<Mutex<EngineState>>,
        poll_interval: Duration,
        on_state_change: F,
    ) -> Self
    where
        F: Fn(&[PreemptionTransition], &[(String, WindowId)]) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("crunch-mouse-human-monitor".into())
            .spawn(move || {
                let mut was_monitoring = false;
                while !stop_c.load(Ordering::Relaxed) {
                    let (acquired, has_paused) = {
                        state
                            .lock()
                            .map(|st| (st.acquired_windows(), st.has_human_paused_agents()))
                            .unwrap_or_default()
                    };

                    if !acquired.is_empty() || has_paused {
                        let sample = sample_human_activity();
                        if !was_monitoring {
                            // First poll after an unassigned gap: drain key bits and sync baseline only.
                            if let Ok(mut st) = state.lock() {
                                st.sync_human_baseline(sample);
                            }
                            was_monitoring = true;
                            thread::sleep(poll_interval);
                            continue;
                        }
                        let mut live_targets = Vec::with_capacity(acquired.len());
                        let mut closed_windows: Vec<(String, WindowId)> = Vec::new();

                        for (agent_id, wid) in acquired {
                            let hwnd = u64_to_hwnd(wid.hwnd);
                            if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
                                closed_windows.push((agent_id, wid));
                                continue;
                            }
                            if let Some(info) = resolve_window_id(wid, &|_| None) {
                                live_targets.push((
                                    agent_id,
                                    AcquiredWindowTarget {
                                        window_id: wid,
                                        window_rect: info.window_rect,
                                        visible: info.visible,
                                        minimized: info.minimized,
                                    },
                                ));
                            } else {
                                closed_windows.push((agent_id, wid));
                            }
                        }

                        let mut transitions = Vec::new();
                        if let Ok(mut st) = state.lock() {
                            for &(_, wid) in &closed_windows {
                                let _ = st.cleanup_closed_window(wid);
                            }
                            transitions = st.process_human_sample(sample, &live_targets);
                        }
                        if !transitions.is_empty() || !closed_windows.is_empty() {
                            on_state_change(&transitions, &closed_windows);
                        }
                    } else if was_monitoring {
                        if let Ok(mut st) = state.lock() {
                            st.reset_human_baseline();
                        }
                        was_monitoring = false;
                    }

                    thread::sleep(poll_interval);
                }
            })
            .ok();

        Self { stop, handle }
    }
}

impl Drop for HumanPriorityMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_scanned_physical_keyboard_vk;

    #[test]
    fn physical_keyboard_vk_scan_excludes_japanese_ime_and_toggle_state_keys() {
        // Japanese Windows 11 MS-IME always-asserted state keys must never be scanned.
        assert!(!is_scanned_physical_keyboard_vk(0xF0)); // VK_DBE_ALPHANUMERIC
        assert!(!is_scanned_physical_keyboard_vk(0xF3)); // VK_OEM_AUTO
        assert!(!is_scanned_physical_keyboard_vk(0xF4)); // VK_OEM_ENLW
        for vk in 0xE5..=0xFE {
            assert!(
                !is_scanned_physical_keyboard_vk(vk),
                "IME/DBE/OEM state VK 0x{vk:02X} must be excluded"
            );
        }
        // IME control ranges (0x15..=0x1A, 0x1C..=0x1F; 0x1B is VK_ESCAPE), toggle locks, and mouse buttons must be excluded.
        for vk in (0x15..=0x1A).chain(0x1C..=0x1F) {
            assert!(
                !is_scanned_physical_keyboard_vk(vk),
                "IME control VK 0x{vk:02X} must be excluded"
            );
        }
        for vk in [0x01, 0x02, 0x04, 0x05, 0x06, 0x14, 0x90, 0x91] {
            assert!(
                !is_scanned_physical_keyboard_vk(vk),
                "mouse/toggle VK 0x{vk:02X} must be excluded"
            );
        }

        // Standard physical keys must remain covered.
        for vk in [
            0x08, 0x09, 0x0D, 0x10, 0x11, 0x12, 0x1B, 0x20, 0x25, 0x2E, 0x30, 0x39, 0x41, 0x5A,
            0x5B, 0x60, 0x70, 0x87, 0xA0, 0xA5, 0xBA, 0xC0, 0xDB, 0xDF, 0xE2,
        ] {
            assert!(
                is_scanned_physical_keyboard_vk(vk),
                "physical keyboard VK 0x{vk:02X} must be scanned"
            );
        }
    }
}
