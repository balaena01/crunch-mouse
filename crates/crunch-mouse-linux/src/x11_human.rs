use crunch_mouse_core::{EngineState, HumanActivitySample};
use x11rb::protocol::screensaver::ConnectionExt as ScreenSaverExt;

use crate::x11_window::X11Client;

/// Non-blockingly samples live human activity on a shared X11 desktop using
/// `MIT-SCREEN-SAVER` idle time, `QueryPointer`, and `_NET_ACTIVE_WINDOW` (FR-018).
///
/// On isolated virtual displays (or when X11 is unavailable, e.g. pure Wayland/headless),
/// returns an empty `HumanActivitySample::from_platform(..., None, None, None, ...)` so
/// agents are never falsely paused.
pub fn sample_x11_human_activity(
    client: Option<&X11Client>,
    is_isolated_display: bool,
) -> HumanActivitySample {
    let now_ms = EngineState::now_ms();
    if is_isolated_display {
        return HumanActivitySample::from_platform(0, None, None, None, now_ms);
    }
    let Some(x11) = client else {
        return HumanActivitySample::from_platform(0, None, None, None, now_ms);
    };

    let idle_ms: u64 = x11
        .conn
        .screensaver_query_info(x11.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| u64::from(r.ms_since_user_input))
        .unwrap_or(0);
    // Derive a monotonic-like last-input timestamp in wrapping u32 ms.
    let last_input_tick_ms = now_ms.saturating_sub(idle_ms) as u32;

    let fg = x11.get_active_window().map(u64::from);
    let (cursor_pos, cursor_root) = match x11.query_pointer() {
        Some((pt, child)) => (Some(pt), child.map(u64::from)),
        None => (None, None),
    };

    HumanActivitySample::from_platform(last_input_tick_ms, fg, cursor_pos, cursor_root, now_ms)
}
