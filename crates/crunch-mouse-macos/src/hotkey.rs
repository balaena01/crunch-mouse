#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_runtime::{HotkeyConfig, HotkeyHost};

use crate::ffi::{
    has_gui_window_server_session, msg_send_id, msg_send_u8_isize, msg_send_void,
    objc_autoreleasePoolPop, objc_autoreleasePoolPush, objc_class, objc_sel, pump_nsapp_once,
    CFRunLoopGetMain, CFRunLoopRef, CFRunLoopStop, EventHandlerCallRef, EventHandlerRef,
    EventHotKeyID, EventHotKeyRef, EventRef, EventTypeSpec, GetEventDispatcherTarget,
    GetEventParameter, InstallEventHandler, OSStatus, RegisterEventHotKey, RemoveEventHandler,
    UnregisterEventHotKey, EVENT_NOT_HANDLED_ERR, K_EVENT_CLASS_KEYBOARD, K_EVENT_HOT_KEY_PRESSED,
    K_EVENT_PARAM_DIRECT_OBJECT, TYPE_EVENT_HOT_KEY_ID,
};
use crate::protocol::{
    decode_json_line, encode_json_line, map_hotkey_config_to_macos, select_helper_executable,
    HotkeyHelperEvent,
};

const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"CMHK");
const HOTKEY_ID_VALUE: u32 = 1;
const HELPER_START_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_STOP_TIMEOUT: Duration = Duration::from_millis(300);

/// Global macOS emergency-stop hotkey host backed by Carbon `RegisterEventHotKey`
/// inside a dedicated helper subprocess (`crunch-mouse macos-hotkey-helper`) so the
/// MCP stdio main thread is never blocked and no `.app` bundle or Accessibility grant is required.
pub struct MacosHotkeyManager {
    registered: bool,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    reader: Option<JoinHandle<()>>,
}

impl MacosHotkeyManager {
    /// Starts the macOS Carbon global hotkey helper subprocess.
    /// Returns `None` cleanly on headless CI runners (no WindowServer session) or if
    /// registration fails.
    pub fn start(
        config: HotkeyConfig,
        emergency_flag: Arc<AtomicBool>,
        on_trigger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Option<Self> {
        if !has_gui_window_server_session() {
            return None;
        }
        let _ = map_hotkey_config_to_macos(config)?;
        let current = std::env::current_exe().ok();
        let env_override = std::env::var_os("CRUNCH_MOUSE_HELPER_BIN");
        let exe = select_helper_executable(
            current.as_deref(),
            env_override.as_deref().map(Path::new),
        )?;

        let mut child = Command::new(exe)
            .arg("macos-hotkey-helper")
            .arg("--modifiers")
            .arg(config.modifiers.to_string())
            .arg("--vk")
            .arg(config.vk.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let (ready_tx, ready_rx) = mpsc::channel::<HotkeyHelperEvent>();
        let reader = thread::Builder::new()
            .name("crunch-mouse-macos-hotkey-reader".into())
            .spawn(move || {
                let mut br = BufReader::new(stdout);
                let mut line = String::new();
                let mut sent_ready = false;
                while let Ok(n) = br.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    if let Some(ev) = decode_json_line::<HotkeyHelperEvent>(&line) {
                        if !sent_ready {
                            sent_ready = true;
                            let _ = ready_tx.send(ev.clone());
                        }
                        if let HotkeyHelperEvent::Triggered { reason } = ev {
                            emergency_flag.store(true, Ordering::SeqCst);
                            on_trigger(&reason);
                        }
                    }
                    line.clear();
                }
            })
            .ok();

        if reader.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        let initial = ready_rx.recv_timeout(HELPER_START_TIMEOUT).ok();
        match initial {
            Some(HotkeyHelperEvent::Ready {
                registered: true, ..
            }) => Some(Self {
                registered: true,
                stdin: Mutex::new(Some(stdin)),
                child: Mutex::new(Some(child)),
                reader,
            }),
            _ => {
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = reader {
                    let _ = h.join();
                }
                None
            }
        }
    }
}

impl HotkeyHost for MacosHotkeyManager {
    fn is_registered(&self) -> bool {
        self.registered
            && self.reader.as_ref().is_some_and(|h| !h.is_finished())
            && self.child.lock().ok().is_some_and(|mut child| {
                child
                    .as_mut()
                    .is_some_and(|process| matches!(process.try_wait(), Ok(None)))
            })
    }
}

impl Drop for MacosHotkeyManager {
    fn drop(&mut self) {
        // Closing stdin signals the helper to exit its Carbon/AppKit loop and call UnregisterEventHotKey.
        if let Ok(mut guard) = self.stdin.lock() {
            let _ = guard.take();
        }
        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = child_opt {
            let deadline = Instant::now() + HELPER_STOP_TIMEOUT;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

struct CarbonCallbackContext {
    expected_id: EventHotKeyID,
    trigger_label: String,
}

unsafe extern "C" fn carbon_hotkey_callback(
    _next_handler: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus {
    if event.is_null() || user_data.is_null() {
        return EVENT_NOT_HANDLED_ERR;
    }
    let ctx = &*user_data.cast::<CarbonCallbackContext>();
    let mut pressed = EventHotKeyID::default();
    let status = GetEventParameter(
        event,
        K_EVENT_PARAM_DIRECT_OBJECT,
        TYPE_EVENT_HOT_KEY_ID,
        ptr::null_mut(),
        std::mem::size_of::<EventHotKeyID>(),
        ptr::null_mut(),
        (&mut pressed as *mut EventHotKeyID).cast::<c_void>(),
    );
    if status == 0 && pressed == ctx.expected_id {
        emit_event(&HotkeyHelperEvent::Triggered {
            reason: ctx.trigger_label.clone(),
        });
        0
    } else {
        EVENT_NOT_HANDLED_ERR
    }
}

fn emit_event(ev: &HotkeyHelperEvent) {
    if let Some(line) = encode_json_line(ev) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

/// Entrypoint for hidden subcommand `crunch-mouse macos-hotkey-helper`.
///
/// Must execute on the process **main thread** so Carbon HIToolbox + AppKit event dispatch
/// works reliably on macOS 12–15+ (`aarch64` & `x86_64`) without `.app` bundles or Accessibility.
pub fn run_macos_hotkey_helper(config: HotkeyConfig) -> i32 {
    if !has_gui_window_server_session() {
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: "no active macOS WindowServer GUI session (headless/CI)".into(),
        });
        return 0;
    }

    let Some(spec) = map_hotkey_config_to_macos(config) else {
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: format!("unsupported hotkey virtual key 0x{:X}", config.vk),
        });
        return 0;
    };

    // Bootstrap headless-policy NSApplication (Prohibited = 2: no Dock icon, no menu takeover).
    let app = unsafe {
        let pool = objc_autoreleasePoolPush();
        let app_cls = objc_class(c"NSApplication");
        let app = msg_send_id(app_cls, objc_sel(c"sharedApplication"));
        if !app.is_null() {
            let _ = msg_send_u8_isize(app, objc_sel(c"setActivationPolicy:"), 2);
            msg_send_void(app, objc_sel(c"finishLaunching"));
        }
        objc_autoreleasePoolPop(pool);
        app
    };
    if app.is_null() {
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: "failed to initialize NSApplication for Carbon hotkey loop".into(),
        });
        return 0;
    }

    let target = unsafe { GetEventDispatcherTarget() };
    if target.is_null() {
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: "Carbon GetEventDispatcherTarget returned null".into(),
        });
        return 0;
    }

    let expected_id = EventHotKeyID {
        signature: HOTKEY_SIGNATURE,
        id: HOTKEY_ID_VALUE,
    };
    let ctx_box = Box::new(CarbonCallbackContext {
        expected_id,
        trigger_label: spec.trigger_label.clone(),
    });
    let ctx_ptr = Box::into_raw(ctx_box);

    let event_spec = EventTypeSpec {
        event_class: K_EVENT_CLASS_KEYBOARD,
        event_kind: K_EVENT_HOT_KEY_PRESSED,
    };
    let mut handler_ref: EventHandlerRef = ptr::null_mut();
    let install_status = unsafe {
        InstallEventHandler(
            target,
            carbon_hotkey_callback,
            1,
            &event_spec,
            ctx_ptr.cast::<c_void>(),
            &mut handler_ref,
        )
    };
    if install_status != 0 || handler_ref.is_null() {
        unsafe { drop(Box::from_raw(ctx_ptr)) };
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: format!("Carbon InstallEventHandler failed with OSStatus {install_status}"),
        });
        return 0;
    }

    let mut hotkey_ref: EventHotKeyRef = ptr::null_mut();
    let reg_status = unsafe {
        RegisterEventHotKey(
            spec.key_code,
            spec.modifiers,
            expected_id,
            target,
            0,
            &mut hotkey_ref,
        )
    };
    if reg_status != 0 || hotkey_ref.is_null() {
        unsafe {
            let _ = RemoveEventHandler(handler_ref);
            drop(Box::from_raw(ctx_ptr));
        }
        emit_event(&HotkeyHelperEvent::Unavailable {
            reason: format!("Carbon RegisterEventHotKey failed with OSStatus {reg_status}"),
        });
        return 0;
    }

    emit_event(&HotkeyHelperEvent::Ready {
        registered: true,
        label: spec.trigger_label,
    });

    // Watch stdin for EOF or explicit shutdown so the helper always exits with its parent.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop_flag);
    let main_rl_addr = unsafe { CFRunLoopGetMain() as usize };
    let _watcher = thread::Builder::new()
        .name("crunch-mouse-macos-hotkey-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut br = BufReader::new(stdin.lock());
            let mut line = String::new();
            loop {
                line.clear();
                match br.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.trim().eq_ignore_ascii_case("shutdown") {
                            break;
                        }
                    }
                }
            }
            stop_w.store(true, Ordering::SeqCst);
            if main_rl_addr != 0 {
                unsafe { CFRunLoopStop(main_rl_addr as CFRunLoopRef) };
            }
        });

    while !stop_flag.load(Ordering::Acquire) {
        unsafe { pump_nsapp_once(app, 0.05) };
    }

    unsafe {
        let _ = UnregisterEventHotKey(hotkey_ref);
        let _ = RemoveEventHandler(handler_ref);
        drop(Box::from_raw(ctx_ptr));
    }
    0
}
