use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crunch_mouse_core::{AcquiredWindowTarget, EngineState, HumanActivitySample};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::window_discovery::{
    get_foreground_hwnd, get_physical_cursor_pos, resolve_window_id, u64_to_hwnd,
};

/// Samples live human input state non-blockingly using `GetLastInputInfo`,
/// `GetForegroundWindow`, and `GetCursorPos` (never installs blocking input hooks, FR-018).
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
    HumanActivitySample {
        last_input_tick_ms: tick,
        foreground_hwnd: get_foreground_hwnd(),
        cursor_pos: get_physical_cursor_pos(),
        sampled_at_ms: EngineState::now_ms(),
    }
}

/// Non-blocking background monitor that detects:
/// 1. Human intervention on AI-acquired windows -> auto-pause (FR-018)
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
        F: Fn() + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("crunch-mouse-human-monitor".into())
            .spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let acquired = {
                        state
                            .lock()
                            .map(|st| st.acquired_windows())
                            .unwrap_or_default()
                    };

                    if !acquired.is_empty() {
                        let sample = sample_human_activity();
                        let mut live_targets = Vec::with_capacity(acquired.len());
                        let mut closed_windows = Vec::new();

                        for (agent_id, wid) in acquired {
                            let hwnd = u64_to_hwnd(wid.hwnd);
                            if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
                                closed_windows.push(wid);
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
                                closed_windows.push(wid);
                            }
                        }

                        let mut changed = false;
                        if let Ok(mut st) = state.lock() {
                            for wid in closed_windows {
                                let _ = st.cleanup_closed_window(wid);
                                changed = true;
                            }
                            let transitions = st.process_human_sample(sample, &live_targets);
                            if !transitions.is_empty() {
                                changed = true;
                            }
                        }
                        if changed {
                            on_state_change();
                        }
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
