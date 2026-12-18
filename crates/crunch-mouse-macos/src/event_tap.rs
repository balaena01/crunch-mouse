#![cfg(target_os = "macos")]
//! Listen-only Quartz event tap for human-input detection.
//!
//! The tap never modifies or swallows events (`kCGEventTapOptionListenOnly`). It feeds the
//! pure rules in [`crate::event_filter`]: events Crunch Mouse posted itself and modifier-only
//! traffic from key remappers never count as human input.
//!
//! It starts lazily, only when keyboard events are visible without prompting (Input
//! Monitoring already granted). Otherwise, or with `CRUNCH_MOUSE_MACOS_EVENT_TAP=0`, the
//! monitor keeps using the OS idle timer exactly as before.
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use crunch_mouse_core::EngineState;

use crate::event_filter::{
    classify, event_mask, HumanInputLedger, QuartzEventFacts, TapActivity, TapSampler,
    TapVerdict, EVENT_FLAGS_CHANGED, EVENT_KEY_DOWN, EVENT_KEY_UP, EVENT_SCROLL_WHEEL,
    EVENT_TAP_DISABLED_BY_TIMEOUT, EVENT_TAP_DISABLED_BY_USER_INPUT, FIELD_KEYBOARD_AUTOREPEAT,
    FIELD_KEYBOARD_KEYCODE, FIELD_MOUSE_DELTA_X, FIELD_MOUSE_DELTA_Y, FIELD_SCROLL_DELTA_AXIS_1,
    FIELD_SCROLL_DELTA_AXIS_2, FIELD_SOURCE_UNIX_PROCESS_ID, FIELD_SOURCE_USER_DATA,
};
use crate::ffi::{
    has_gui_window_server_session, kCFRunLoopCommonModes, listen_event_access_granted,
    CFMachPortCreateRunLoopSource, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRun,
    CGEventGetFlags, CGEventGetIntegerValueField, CGEventRef, CGEventTapCreate, CGEventTapEnable,
    CGEventTapProxy, CGEventType, CfOwned, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
    K_CG_HEAD_INSERT_EVENT_TAP, K_CG_SESSION_EVENT_TAP,
};

pub(crate) struct HumanEventTap {
    ledger: HumanInputLedger,
    own_pid: i64,
    port: AtomicPtr<c_void>,
    running: AtomicBool,
    sampler: Mutex<TapSampler>,
}

static TAP: OnceLock<Option<&'static HumanEventTap>> = OnceLock::new();

/// The running tap, started on first use. `None` means "use the idle-timer fallback".
pub(crate) fn human_event_tap() -> Option<&'static HumanEventTap> {
    (*TAP.get_or_init(start)).filter(|tap| tap.running.load(Ordering::Acquire))
}

impl HumanEventTap {
    /// Activity since the previous sample. `idle_human_ms` is the OS idle timer converted to
    /// the `EngineState::now_ms` clock; it is used only across tap gaps.
    pub(crate) fn activity(&self, idle_human_ms: u64) -> TapActivity {
        let snapshot = self.ledger.snapshot();
        self.sampler
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sample(snapshot, idle_human_ms)
    }
}

fn start() -> Option<&'static HumanEventTap> {
    if std::env::var("CRUNCH_MOUSE_MACOS_EVENT_TAP").ok().as_deref() == Some("0") {
        return None;
    }
    // Checking first means creating the tap never shows a permission prompt.
    if !has_gui_window_server_session() || !listen_event_access_granted() {
        return None;
    }
    let tap: &'static HumanEventTap = Box::leak(Box::new(HumanEventTap {
        ledger: HumanInputLedger::default(),
        own_pid: i64::from(std::process::id()),
        port: AtomicPtr::new(ptr::null_mut()),
        running: AtomicBool::new(false),
        sampler: Mutex::new(TapSampler::default()),
    }));
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("crunch-mouse-event-tap".into())
        .spawn(move || run_tap(tap, ready_tx))
        .ok()?;
    matches!(ready_rx.recv_timeout(Duration::from_secs(2)), Ok(true)).then_some(tap)
}

fn run_tap(tap: &'static HumanEventTap, ready: mpsc::Sender<bool>) {
    let ctx = tap as *const HumanEventTap as *mut c_void;
    let port = CfOwned::from_owned(unsafe {
        CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
            event_mask(true),
            tap_callback,
            ctx,
        )
    });
    let Some(port) = port else {
        let _ = ready.send(false);
        return;
    };
    let Some(source) = CfOwned::from_owned(unsafe {
        CFMachPortCreateRunLoopSource(ptr::null(), port.as_ptr(), 0)
    }) else {
        let _ = ready.send(false);
        return;
    };
    tap.port.store(port.as_ptr().cast_mut(), Ordering::Release);
    unsafe {
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source.as_ptr(), kCFRunLoopCommonModes);
        CGEventTapEnable(port.as_ptr(), true);
    }
    tap.running.store(true, Ordering::Release);
    let _ = ready.send(true);
    // Returns only when the tap's source is gone (for example the port was invalidated).
    unsafe { CFRunLoopRun() };
    tap.running.store(false, Ordering::Release);
    tap.port.store(ptr::null_mut(), Ordering::Release);
}

/// Reads only the fields the rules need. Must never panic (it runs inside a C callback).
unsafe fn read_facts(event_type: CGEventType, event: CGEventRef) -> QuartzEventFacts {
    let field = |f| CGEventGetIntegerValueField(event, f);
    let mut facts = QuartzEventFacts {
        event_type,
        flags: CGEventGetFlags(event),
        user_data: field(FIELD_SOURCE_USER_DATA),
        source_pid: field(FIELD_SOURCE_UNIX_PROCESS_ID),
        ..QuartzEventFacts::default()
    };
    match event_type {
        EVENT_KEY_DOWN | EVENT_KEY_UP | EVENT_FLAGS_CHANGED => {
            facts.keycode = field(FIELD_KEYBOARD_KEYCODE);
            facts.autorepeat = field(FIELD_KEYBOARD_AUTOREPEAT) != 0;
        }
        EVENT_SCROLL_WHEEL => {
            facts.scroll_dy = field(FIELD_SCROLL_DELTA_AXIS_1);
            facts.scroll_dx = field(FIELD_SCROLL_DELTA_AXIS_2);
        }
        _ => {
            facts.mouse_dx = field(FIELD_MOUSE_DELTA_X);
            facts.mouse_dy = field(FIELD_MOUSE_DELTA_Y);
        }
    }
    facts
}

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: CGEventRef,
    ctx: *mut c_void,
) -> CGEventRef {
    if ctx.is_null() {
        return event;
    }
    let tap = &*(ctx as *const HumanEventTap);
    let disabled = event_type == EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == EVENT_TAP_DISABLED_BY_USER_INPUT;
    let facts = if disabled || event.is_null() {
        QuartzEventFacts {
            event_type,
            ..QuartzEventFacts::default()
        }
    } else {
        read_facts(event_type, event)
    };
    let verdict = classify(&facts, tap.own_pid);
    tap.ledger.record(verdict, EngineState::now_ms());
    if verdict == TapVerdict::TapDisabled {
        let port = tap.port.load(Ordering::Acquire);
        if !port.is_null() {
            CGEventTapEnable(port.cast_const(), true);
        }
    }
    event
}
