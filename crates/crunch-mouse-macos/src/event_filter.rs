//! Pure Quartz event rules shared by the macOS human-input tap and the pid-targeted keyboard
//! backend. No FFI here, so every rule is unit-tested on all platforms.
//!
//! - Self-tag: every event Crunch Mouse posts carries [`SELF_EVENT_TAG`] in
//!   `kCGEventSourceUserData`. The tap ignores an event only when the tag *and* the source
//!   process match, so another process cannot hide human input by copying the tag value.
//! - Modifier noise: key remappers (Karabiner-Elements and similar) emit `FlagsChanged`
//!   events, modifier key codes and zero-delta pointer events to keep modifier state in sync.
//!   None of them act on a window by themselves, so they never count as human intervention.
//!   Real key presses, clicks, drags and scrolls still do, whatever their flags say.
//! - Pid posting: only keyboard actions, only with explicit flags limited to
//!   [`MODIFIER_MASK`], so physically held or remapped modifiers never leak into AI input.
use std::sync::atomic::{AtomicU64, Ordering};

use crunch_mouse_core::backend::dispatch_chord;
use crunch_mouse_core::InputAction;

/// `kCGEventSourceUserData` value stamped on every event Crunch Mouse posts ("CMOUSEv1").
pub const SELF_EVENT_TAG: i64 = 0x434D_4F55_5345_7631;

// `CGEventType`
pub const EVENT_LEFT_MOUSE_DOWN: u32 = 1;
pub const EVENT_LEFT_MOUSE_UP: u32 = 2;
pub const EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
pub const EVENT_RIGHT_MOUSE_UP: u32 = 4;
pub const EVENT_MOUSE_MOVED: u32 = 5;
pub const EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
pub const EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
pub const EVENT_KEY_DOWN: u32 = 10;
pub const EVENT_KEY_UP: u32 = 11;
pub const EVENT_FLAGS_CHANGED: u32 = 12;
pub const EVENT_SCROLL_WHEEL: u32 = 22;
pub const EVENT_OTHER_MOUSE_DOWN: u32 = 25;
pub const EVENT_OTHER_MOUSE_UP: u32 = 26;
pub const EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
pub const EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
pub const EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

// `CGEventField`
pub const FIELD_MOUSE_DELTA_X: u32 = 4;
pub const FIELD_MOUSE_DELTA_Y: u32 = 5;
pub const FIELD_KEYBOARD_AUTOREPEAT: u32 = 8;
pub const FIELD_KEYBOARD_KEYCODE: u32 = 9;
pub const FIELD_SCROLL_DELTA_AXIS_1: u32 = 11;
pub const FIELD_SCROLL_DELTA_AXIS_2: u32 = 12;
pub const FIELD_SOURCE_UNIX_PROCESS_ID: u32 = 41;
pub const FIELD_SOURCE_USER_DATA: u32 = 42;

// `CGEventFlags`
pub const FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_ALTERNATE: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;
pub const FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
pub const FLAG_SECONDARY_FN: u64 = 0x0080_0000;
/// The only modifier bits that change what a key press means to an application.
/// Caps Lock, numeric-pad, Fn and the device-dependent left/right bits are excluded.
pub const MODIFIER_MASK: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_ALTERNATE | FLAG_COMMAND;

/// `CGEventMaskBit` for every event the human-input tap listens to.
pub const fn event_mask(keyboard: bool) -> u64 {
    let mouse = (1 << EVENT_LEFT_MOUSE_DOWN)
        | (1 << EVENT_LEFT_MOUSE_UP)
        | (1 << EVENT_RIGHT_MOUSE_DOWN)
        | (1 << EVENT_RIGHT_MOUSE_UP)
        | (1 << EVENT_MOUSE_MOVED)
        | (1 << EVENT_LEFT_MOUSE_DRAGGED)
        | (1 << EVENT_RIGHT_MOUSE_DRAGGED)
        | (1 << EVENT_SCROLL_WHEEL)
        | (1 << EVENT_OTHER_MOUSE_DOWN)
        | (1 << EVENT_OTHER_MOUSE_UP)
        | (1 << EVENT_OTHER_MOUSE_DRAGGED);
    if keyboard {
        mouse | (1 << EVENT_KEY_DOWN) | (1 << EVENT_KEY_UP) | (1 << EVENT_FLAGS_CHANGED)
    } else {
        mouse
    }
}

/// Fields read from one tapped event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuartzEventFacts {
    pub event_type: u32,
    pub flags: u64,
    pub keycode: i64,
    pub autorepeat: bool,
    pub user_data: i64,
    pub source_pid: i64,
    pub mouse_dx: i64,
    pub mouse_dy: i64,
    pub scroll_dy: i64,
    pub scroll_dx: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapVerdict {
    /// Posted by this process. Never human.
    SelfGenerated,
    /// Modifier-only or zero-movement synchronisation traffic (remappers, Caps Lock LED, Fn).
    ModifierNoise,
    /// The system disabled the tap; events may have been missed.
    TapDisabled,
    Keyboard,
    MouseButton,
    Scroll,
    PointerMove,
    /// Releases and other events that never start an intervention on their own.
    Ignored,
}

/// The tag alone is not trusted: the source process must be this process too.
/// `CGEventPostToPid` may leave the source pid unset (0), which is accepted.
pub fn is_self_generated(facts: &QuartzEventFacts, own_pid: i64) -> bool {
    facts.user_data == SELF_EVENT_TAG && (facts.source_pid == own_pid || facts.source_pid == 0)
}

/// Virtual key codes of modifier keys (Command, Shift, Caps Lock, Option, Control, Fn).
pub fn is_modifier_keycode(keycode: i64) -> bool {
    (0x36..=0x3F).contains(&keycode)
}

/// Only Shift, Control, Option and Command survive; everything a remapper flips is dropped.
pub const fn effective_modifiers(flags: u64) -> u64 {
    flags & MODIFIER_MASK
}

pub fn classify(facts: &QuartzEventFacts, own_pid: i64) -> TapVerdict {
    let t = facts.event_type;
    if t == EVENT_TAP_DISABLED_BY_TIMEOUT || t == EVENT_TAP_DISABLED_BY_USER_INPUT {
        return TapVerdict::TapDisabled;
    }
    if is_self_generated(facts, own_pid) {
        return TapVerdict::SelfGenerated;
    }
    let moved = facts.mouse_dx != 0 || facts.mouse_dy != 0;
    match t {
        EVENT_FLAGS_CHANGED => TapVerdict::ModifierNoise,
        EVENT_KEY_DOWN if is_modifier_keycode(facts.keycode) => TapVerdict::ModifierNoise,
        EVENT_KEY_DOWN => TapVerdict::Keyboard,
        EVENT_LEFT_MOUSE_DOWN | EVENT_RIGHT_MOUSE_DOWN | EVENT_OTHER_MOUSE_DOWN => {
            TapVerdict::MouseButton
        }
        EVENT_LEFT_MOUSE_DRAGGED | EVENT_RIGHT_MOUSE_DRAGGED | EVENT_OTHER_MOUSE_DRAGGED
            if moved =>
        {
            TapVerdict::MouseButton
        }
        EVENT_MOUSE_MOVED if moved => TapVerdict::PointerMove,
        EVENT_MOUSE_MOVED
        | EVENT_LEFT_MOUSE_DRAGGED
        | EVENT_RIGHT_MOUSE_DRAGGED
        | EVENT_OTHER_MOUSE_DRAGGED => TapVerdict::ModifierNoise,
        EVENT_SCROLL_WHEEL if facts.scroll_dx != 0 || facts.scroll_dy != 0 => TapVerdict::Scroll,
        _ => TapVerdict::Ignored,
    }
}

/// Lock-free counters written by the tap callback and read by the sampler.
#[derive(Debug, Default)]
pub struct HumanInputLedger {
    last_human_ms: AtomicU64,
    keyboard: AtomicU64,
    buttons: AtomicU64,
    self_events: AtomicU64,
    modifier_noise: AtomicU64,
    gaps: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub last_human_ms: u64,
    pub keyboard: u64,
    pub buttons: u64,
    pub self_events: u64,
    pub modifier_noise: u64,
    pub gaps: u64,
}

impl HumanInputLedger {
    pub fn record(&self, verdict: TapVerdict, now_ms: u64) {
        let touch = |counter: Option<&AtomicU64>| {
            if let Some(c) = counter {
                c.fetch_add(1, Ordering::Relaxed);
            }
            // Strictly increasing, so two human events in the same millisecond still change
            // the tick the tracker compares.
            let mut prev = self.last_human_ms.load(Ordering::Relaxed);
            while let Err(seen) = self.last_human_ms.compare_exchange_weak(
                prev,
                now_ms.max(prev.saturating_add(1)),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                prev = seen;
            }
        };
        match verdict {
            TapVerdict::Keyboard => touch(Some(&self.keyboard)),
            TapVerdict::MouseButton => touch(Some(&self.buttons)),
            TapVerdict::Scroll => touch(None),
            // Hovering never pauses in STRICT_ISOLATED, and the sampled cursor position already
            // reports movement. Touching the tick here would turn a move-and-return between two
            // samples into a "stationary click".
            TapVerdict::PointerMove => {}
            TapVerdict::SelfGenerated => {
                self.self_events.fetch_add(1, Ordering::Relaxed);
            }
            TapVerdict::ModifierNoise => {
                self.modifier_noise.fetch_add(1, Ordering::Relaxed);
            }
            TapVerdict::TapDisabled => {
                self.gaps.fetch_add(1, Ordering::Relaxed);
            }
            TapVerdict::Ignored => {}
        }
    }

    pub fn snapshot(&self) -> LedgerSnapshot {
        LedgerSnapshot {
            last_human_ms: self.last_human_ms.load(Ordering::Relaxed),
            keyboard: self.keyboard.load(Ordering::Relaxed),
            buttons: self.buttons.load(Ordering::Relaxed),
            self_events: self.self_events.load(Ordering::Relaxed),
            modifier_noise: self.modifier_noise.load(Ordering::Relaxed),
            gaps: self.gaps.load(Ordering::Relaxed),
        }
    }
}

/// Activity since the previous sample, in the shape `HumanActivitySample` expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapActivity {
    /// Wrapping millisecond tick that changes only on human input.
    pub last_input_tick_ms: u32,
    pub keyboard_active: bool,
    pub mouse_button_active: bool,
    /// The tap was disabled since the last sample. The caller must merge the OS idle timer so
    /// a missed human event still pauses the agent.
    pub missed_events: bool,
}

pub fn tap_activity(previous: Option<LedgerSnapshot>, current: LedgerSnapshot) -> TapActivity {
    let prev = previous.unwrap_or(current);
    TapActivity {
        last_input_tick_ms: current.last_human_ms as u32,
        keyboard_active: current.keyboard != prev.keyboard,
        mouse_button_active: current.buttons != prev.buttons,
        missed_events: current.gaps != prev.gaps,
    }
}

/// Turns ledger snapshots into the tick the tracker compares. The tick only moves forward and
/// only on human input. When the tap missed events (it was disabled by the system), the OS
/// idle timer is merged in for that sample, so a missed human event still pauses (fail-safe).
#[derive(Debug, Default)]
pub struct TapSampler {
    prev: Option<LedgerSnapshot>,
    reported_ms: u64,
}

impl TapSampler {
    /// `idle_human_ms`: time of the last input of any kind from the OS idle timer, on the
    /// same clock as the ledger.
    pub fn sample(&mut self, current: LedgerSnapshot, idle_human_ms: u64) -> TapActivity {
        let mut activity = tap_activity(self.prev, current);
        self.prev = Some(current);
        let mut reported = self.reported_ms.max(current.last_human_ms);
        if activity.missed_events {
            reported = reported.max(idle_human_ms);
        }
        self.reported_ms = reported;
        activity.last_input_tick_ms = reported as u32;
        activity
    }
}

/// macOS ANSI virtual key code for a key name used by `press_key`.
pub fn mac_keycode(name: &str) -> Option<u16> {
    let lower = name.trim().to_ascii_lowercase();
    let code = match lower.as_str() {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" | "equal" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" | "minus" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "enter" | "return" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "'" => 0x27,
        "k" => 0x28,
        ";" => 0x29,
        "\\" => 0x2A,
        "," | "comma" => 0x2B,
        "/" | "slash" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." | "period" => 0x2F,
        "tab" => 0x30,
        "space" | " " => 0x31,
        "`" => 0x32,
        "backspace" => 0x33,
        "escape" | "esc" => 0x35,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f3" => 0x63,
        "f8" => 0x64,
        "f9" => 0x65,
        "f11" => 0x67,
        "f10" => 0x6D,
        "f12" => 0x6F,
        "home" => 0x73,
        "pageup" | "page_up" => 0x74,
        "delete" | "del" | "forwarddelete" => 0x75,
        "f4" => 0x76,
        "end" => 0x77,
        "f2" => 0x78,
        "pagedown" | "page_down" => 0x79,
        "f1" => 0x7A,
        "left" | "arrowleft" => 0x7B,
        "right" | "arrowright" => 0x7C,
        "down" | "arrowdown" => 0x7D,
        "up" | "arrowup" => 0x7E,
        _ => return None,
    };
    Some(code)
}

/// One key of a pid-posted chord: its key code and the modifier flag it contributes (0 for
/// ordinary keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacKey {
    pub code: u16,
    pub flag: u64,
}

/// A modifier key for a pid-posted chord.
pub fn mac_modifier(name: &str) -> Option<MacKey> {
    let (code, flag) = match name.trim().to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "win" => (0x37, FLAG_COMMAND),
        "shift" => (0x38, FLAG_SHIFT),
        "alt" | "option" | "opt" => (0x3A, FLAG_ALTERNATE),
        "ctrl" | "control" => (0x3B, FLAG_CONTROL),
        _ => return None,
    };
    Some(MacKey { code, flag })
}

/// Modifiers and main key of a `press_key` chord. Fails before anything is sent.
pub fn parse_chord(key: &str, modifiers: &[String]) -> Result<(Vec<MacKey>, MacKey), &'static str> {
    let main = MacKey {
        code: mac_keycode(key).ok_or("unknown key for macOS")?,
        flag: 0,
    };
    let mods = modifiers
        .iter()
        .map(|m| mac_modifier(m).ok_or("unknown modifier for macOS"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((mods, main))
}

/// Modifier state of a chord being posted. Each event carries exactly the modifiers this
/// chord holds, never the human's or a remapper's.
#[derive(Debug, Default, Clone, Copy)]
pub struct ChordFlags(u64);

impl ChordFlags {
    /// Flags for the event that presses (`down`) or releases `key`.
    pub fn apply(&mut self, down: bool, key: MacKey) -> u64 {
        if down {
            self.0 |= key.flag;
        } else {
            self.0 &= !key.flag;
        }
        effective_modifiers(self.0)
    }
}

/// One keyboard event to post. `flags` is already limited to [`MODIFIER_MASK`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedKey {
    pub keycode: u16,
    pub down: bool,
    pub flags: u64,
    /// UTF-16 text attached with `CGEventKeyboardSetUnicodeString` (text input only).
    pub text: Vec<u16>,
}

/// Longest UTF-16 run attached to one key event (Quartz truncates longer strings).
pub const MAX_UNICODE_CHUNK: usize = 20;

/// Plan the events for a keyboard action. Mouse and element actions are not pid-postable.
/// The pid backend posts `type_text` chunk by chunk and `press_key` through the same
/// `dispatch_chord` + [`ChordFlags`] path used here.
pub fn plan_pid_keys(action: &InputAction) -> Result<Vec<PlannedKey>, &'static str> {
    match action {
        InputAction::TypeText { text, .. } => Ok(text_chunks(text)
            .into_iter()
            .flat_map(|chunk| {
                [true, false].map(|down| PlannedKey {
                    keycode: 0,
                    down,
                    flags: 0,
                    text: chunk.clone(),
                })
            })
            .collect()),
        InputAction::PressKey { key, modifiers } => {
            let (mods, main) = parse_chord(key, modifiers)?;
            let mut out = Vec::with_capacity(mods.len() * 2 + 2);
            let mut flags = ChordFlags::default();
            dispatch_chord(&mods, main, &|| Ok(()), |down, k| {
                out.push(key_event(k.code, down, flags.apply(down, k)));
                Ok(())
            })
            .map_err(|_| "chord planning failed")?;
            Ok(out)
        }
        _ => Err("only type_text and press_key can be posted to a process"),
    }
}

/// UTF-16 chunks of at most [`MAX_UNICODE_CHUNK`] units. Surrogate pairs are never split.
pub fn text_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    let mut chunk: Vec<u16> = Vec::with_capacity(MAX_UNICODE_CHUNK);
    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        if chunk.len() + units.len() > MAX_UNICODE_CHUNK {
            out.push(std::mem::take(&mut chunk));
        }
        chunk.extend_from_slice(units);
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    out
}

fn key_event(keycode: u16, down: bool, flags: u64) -> PlannedKey {
    PlannedKey {
        keycode,
        down,
        flags: effective_modifiers(flags),
        text: Vec::new(),
    }
}

/// Why a pid-targeted post is refused. Every refusal happens before any event is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidPostRefusal {
    /// `CRUNCH_MOUSE_MACOS_POST_TO_PID` is not set to `1`.
    NotEnabled,
    /// The human-input tap cannot see keyboard events, so posted keys could not be told
    /// apart from the human's and would trigger self-pauses.
    KeyboardMonitorUnavailable,
    /// Accessibility could not confirm that the assigned window is the app's focused
    /// window; keys would land in another window of the same process.
    NotFocusedWindow,
    UnsupportedAction,
}

impl PidPostRefusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotEnabled => "CGEventPostToPid is off. Set CRUNCH_MOUSE_MACOS_POST_TO_PID=1. / CGEventPostToPid は無効です。",
            Self::KeyboardMonitorUnavailable => "Keyboard monitor unavailable, so posted keys cannot be told from human keys. / 人間のキー入力と区別できないため送信しません。",
            Self::NotFocusedWindow => "The assigned window is not its app's focused window. No input sent. / 割り当て窓がアプリのフォーカス窓ではないため送信しません。",
            Self::UnsupportedAction => "Only type_text and press_key can be posted to a process. / プロセス宛て送信はキー入力のみです。",
        }
    }
}

pub fn pid_post_gate(
    enabled: bool,
    keyboard_monitor: bool,
    focused_window: impl FnOnce() -> bool,
    action: &InputAction,
) -> Result<(), PidPostRefusal> {
    if !enabled {
        return Err(PidPostRefusal::NotEnabled);
    }
    if !matches!(
        action,
        InputAction::TypeText { .. } | InputAction::PressKey { .. }
    ) {
        return Err(PidPostRefusal::UnsupportedAction);
    }
    if !keyboard_monitor {
        return Err(PidPostRefusal::KeyboardMonitorUnavailable);
    }
    if !focused_window() {
        return Err(PidPostRefusal::NotFocusedWindow);
    }
    Ok(())
}

/// Opt-in switch for the pid-targeted keyboard backend.
pub fn post_to_pid_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crunch_mouse_core::{MouseButton, OperationMode};

    const ME: i64 = 4242;

    fn ev(event_type: u32) -> QuartzEventFacts {
        QuartzEventFacts {
            event_type,
            source_pid: 77,
            ..Default::default()
        }
    }

    #[test]
    fn self_tag_requires_tag_and_matching_source() {
        let mut key = ev(EVENT_KEY_DOWN);
        key.keycode = 0x00;
        assert_eq!(classify(&key, ME), TapVerdict::Keyboard);
        key.user_data = SELF_EVENT_TAG;
        // Same tag from another process is still human/foreign input.
        assert_eq!(classify(&key, ME), TapVerdict::Keyboard);
        key.source_pid = ME;
        assert_eq!(classify(&key, ME), TapVerdict::SelfGenerated);
        key.source_pid = 0;
        assert_eq!(classify(&key, ME), TapVerdict::SelfGenerated);
        key.user_data = SELF_EVENT_TAG + 1;
        key.source_pid = ME;
        assert_eq!(classify(&key, ME), TapVerdict::Keyboard);
    }

    #[test]
    fn remapper_modifier_traffic_is_noise_but_real_input_is_not() {
        // Karabiner style: flags flutter with Caps Lock / Fn / device bits.
        let mut flags = ev(EVENT_FLAGS_CHANGED);
        flags.flags = FLAG_ALPHA_SHIFT | FLAG_SECONDARY_FN | 0x2;
        assert_eq!(classify(&flags, ME), TapVerdict::ModifierNoise);
        flags.flags = FLAG_COMMAND;
        assert_eq!(classify(&flags, ME), TapVerdict::ModifierNoise);
        // Synthetic key-down of a modifier key code.
        for code in [0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F] {
            let mut k = ev(EVENT_KEY_DOWN);
            k.keycode = code;
            assert_eq!(classify(&k, ME), TapVerdict::ModifierNoise, "{code:#x}");
        }
        // Zero-delta pointer "flag sync" events.
        assert_eq!(classify(&ev(EVENT_MOUSE_MOVED), ME), TapVerdict::ModifierNoise);
        assert_eq!(
            classify(&ev(EVENT_LEFT_MOUSE_DRAGGED), ME),
            TapVerdict::ModifierNoise
        );
        // A real chord: Command flag set on a letter key-down is still keyboard input.
        let mut copy = ev(EVENT_KEY_DOWN);
        copy.keycode = 0x08;
        copy.flags = FLAG_COMMAND | FLAG_NUMERIC_PAD;
        assert_eq!(classify(&copy, ME), TapVerdict::Keyboard);
        copy.autorepeat = true;
        assert_eq!(classify(&copy, ME), TapVerdict::Keyboard);
        assert_eq!(classify(&ev(EVENT_KEY_UP), ME), TapVerdict::Ignored);
        for t in [
            EVENT_LEFT_MOUSE_DOWN,
            EVENT_RIGHT_MOUSE_DOWN,
            EVENT_OTHER_MOUSE_DOWN,
        ] {
            assert_eq!(classify(&ev(t), ME), TapVerdict::MouseButton);
        }
        for t in [EVENT_LEFT_MOUSE_UP, EVENT_RIGHT_MOUSE_UP, EVENT_OTHER_MOUSE_UP] {
            assert_eq!(classify(&ev(t), ME), TapVerdict::Ignored);
        }
        let mut drag = ev(EVENT_LEFT_MOUSE_DRAGGED);
        drag.mouse_dx = 3;
        assert_eq!(classify(&drag, ME), TapVerdict::MouseButton);
        let mut mv = ev(EVENT_MOUSE_MOVED);
        mv.mouse_dy = -1;
        assert_eq!(classify(&mv, ME), TapVerdict::PointerMove);
        let mut wheel = ev(EVENT_SCROLL_WHEEL);
        assert_eq!(classify(&wheel, ME), TapVerdict::Ignored);
        wheel.scroll_dy = -2;
        assert_eq!(classify(&wheel, ME), TapVerdict::Scroll);
        assert_eq!(
            classify(&ev(EVENT_TAP_DISABLED_BY_TIMEOUT), ME),
            TapVerdict::TapDisabled
        );
        assert_eq!(effective_modifiers(u64::MAX), MODIFIER_MASK);
    }

    #[test]
    fn ledger_feeds_the_core_tracker_without_self_or_noise_pauses() {
        use crunch_mouse_core::{
            AcquiredWindowTarget, HumanActivitySample, HumanPreemptionTracker, PointI32,
            PreemptionTransition, RectI32, ResumePolicy, WindowId,
        };
        let ledger = HumanInputLedger::default();
        let target_id = WindowId::from_native(9, 1, 1);
        let acquired = vec![(
            "agent".to_string(),
            AcquiredWindowTarget {
                window_id: target_id,
                window_rect: RectI32::new(0, 0, 500, 500),
                visible: true,
                minimized: false,
            },
        )];
        let mut tracker = HumanPreemptionTracker::new(ResumePolicy::ExplicitResume);
        let mut prev = None;
        let sample = |ledger: &HumanInputLedger, prev: &mut Option<LedgerSnapshot>| {
            let snap = ledger.snapshot();
            let a = tap_activity(*prev, snap);
            *prev = Some(snap);
            HumanActivitySample::from_platform(
                a.last_input_tick_ms,
                Some(target_id.hwnd),
                Some(PointI32::new(100, 100)),
                None,
                10_000,
            )
            .with_keyboard_active(a.keyboard_active)
            .with_mouse_button_active(a.mouse_button_active)
        };
        let mut eval = |s| tracker.evaluate_sample_with_mode(OperationMode::StrictIsolated, s, &acquired);
        assert!(eval(sample(&ledger, &mut prev)).is_empty());
        assert!(eval(sample(&ledger, &mut prev)).is_empty());
        // Our own posted keys and a burst of remapper noise never pause.
        let mut own = ev(EVENT_KEY_DOWN);
        own.user_data = SELF_EVENT_TAG;
        own.source_pid = ME;
        for (i, facts) in [own, ev(EVENT_FLAGS_CHANGED), ev(EVENT_MOUSE_MOVED)]
            .iter()
            .enumerate()
        {
            ledger.record(classify(facts, ME), 1_000 + i as u64);
        }
        assert!(eval(sample(&ledger, &mut prev)).is_empty());
        let snap = ledger.snapshot();
        assert_eq!((snap.self_events, snap.modifier_noise), (1, 2));
        // A genuine key press in the focused target still pauses.
        let mut human = ev(EVENT_KEY_DOWN);
        human.keycode = 0x00;
        ledger.record(classify(&human, ME), 2_000);
        assert!(matches!(
            eval(sample(&ledger, &mut prev)).as_slice(),
            [PreemptionTransition::PausedByHuman { .. }]
        ));
        // Two human events in the same millisecond still move the tick.
        let before = ledger.snapshot().last_human_ms;
        ledger.record(TapVerdict::Scroll, 1);
        assert_eq!(ledger.snapshot().last_human_ms, before + 1);
        let gap = tap_activity(Some(snap), {
            ledger.record(TapVerdict::TapDisabled, 3_000);
            ledger.snapshot()
        });
        assert!(gap.missed_events);
    }

    #[test]
    fn sampler_merges_the_idle_timer_only_across_tap_gaps() {
        let ledger = HumanInputLedger::default();
        let mut sampler = TapSampler::default();
        let first = sampler.sample(ledger.snapshot(), 5_000);
        assert_eq!(first.last_input_tick_ms, 0, "idle timer ignored while the tap is healthy");
        // Remapper noise moves the idle timer but not the tick.
        ledger.record(TapVerdict::ModifierNoise, 6_000);
        assert_eq!(sampler.sample(ledger.snapshot(), 6_000).last_input_tick_ms, 0);
        // Pointer hover is not a tick change either.
        ledger.record(TapVerdict::PointerMove, 6_100);
        assert_eq!(sampler.sample(ledger.snapshot(), 6_100).last_input_tick_ms, 0);
        // A gap: the idle timer is trusted for that one sample, and the tick never goes back.
        ledger.record(TapVerdict::TapDisabled, 7_000);
        let gap = sampler.sample(ledger.snapshot(), 7_000);
        assert!(gap.missed_events);
        assert_eq!(gap.last_input_tick_ms, 7_000);
        let after = sampler.sample(ledger.snapshot(), 8_000);
        assert!(!after.missed_events);
        assert_eq!(after.last_input_tick_ms, 7_000);
        ledger.record(TapVerdict::Keyboard, 9_000);
        let typed = sampler.sample(ledger.snapshot(), 9_000);
        assert_eq!((typed.last_input_tick_ms, typed.keyboard_active), (9_000, true));
    }

    #[test]
    fn pid_plans_keep_flags_explicit_and_chunk_text() {
        let combo = plan_pid_keys(&InputAction::PressKey {
            key: "V".into(),
            modifiers: vec!["cmd".into(), "shift".into()],
        })
        .unwrap();
        let seq: Vec<_> = combo.iter().map(|k| (k.keycode, k.down, k.flags)).collect();
        assert_eq!(
            seq,
            vec![
                (0x37, true, FLAG_COMMAND),
                (0x38, true, FLAG_COMMAND | FLAG_SHIFT),
                (0x09, true, FLAG_COMMAND | FLAG_SHIFT),
                (0x09, false, FLAG_COMMAND | FLAG_SHIFT),
                (0x38, false, FLAG_COMMAND),
                (0x37, false, 0),
            ]
        );
        assert!(plan_pid_keys(&InputAction::PressKey {
            key: "F13".into(),
            modifiers: vec![]
        })
        .is_err());
        assert!(plan_pid_keys(&InputAction::PressKey {
            key: "a".into(),
            modifiers: vec!["hyper".into()]
        })
        .is_err());
        // 21 characters including a surrogate pair never split across chunks.
        let text = format!("{}😀", "a".repeat(19));
        let typed = plan_pid_keys(&InputAction::TypeText {
            text: text.clone(),
            sensitive: true,
        })
        .unwrap();
        assert_eq!(typed.len(), 4);
        assert_eq!(typed[0].text.len(), 19);
        assert_eq!(typed[2].text.len(), 2);
        let rebuilt: Vec<u16> = typed
            .iter()
            .filter(|k| k.down)
            .flat_map(|k| k.text.clone())
            .collect();
        assert_eq!(String::from_utf16(&rebuilt).unwrap(), text);
        assert!(typed.iter().all(|k| k.flags == 0));
        assert_eq!(text_chunks(&"あ".repeat(41)).iter().map(Vec::len).collect::<Vec<_>>(), vec![20, 20, 1]);
        assert!(plan_pid_keys(&InputAction::TypeText {
            text: String::new(),
            sensitive: false
        })
        .unwrap()
        .is_empty());
        assert!(plan_pid_keys(&InputAction::Click {
            x: 1,
            y: 1,
            button: MouseButton::Left
        })
        .is_err());
    }

    #[test]
    fn pid_gate_refuses_before_sending() {
        let key = InputAction::PressKey {
            key: "a".into(),
            modifiers: vec![],
        };
        let click = InputAction::Click {
            x: 0,
            y: 0,
            button: MouseButton::Left,
        };
        let never = || -> bool { panic!("focus probe must not run") };
        assert_eq!(
            pid_post_gate(false, true, never, &key),
            Err(PidPostRefusal::NotEnabled)
        );
        assert_eq!(
            pid_post_gate(true, true, never, &click),
            Err(PidPostRefusal::UnsupportedAction)
        );
        assert_eq!(
            pid_post_gate(true, false, never, &key),
            Err(PidPostRefusal::KeyboardMonitorUnavailable)
        );
        assert_eq!(
            pid_post_gate(true, true, || false, &key),
            Err(PidPostRefusal::NotFocusedWindow)
        );
        assert_eq!(pid_post_gate(true, true, || true, &key), Ok(()));
        assert!(post_to_pid_enabled(Some("1")) && !post_to_pid_enabled(Some("true")));
        assert!(!post_to_pid_enabled(None));
        assert_eq!(event_mask(false) & (1 << EVENT_KEY_DOWN), 0);
        assert_ne!(event_mask(true) & (1 << EVENT_FLAGS_CHANGED), 0);
    }
}
