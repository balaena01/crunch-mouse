use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    AllowedOp, BackendCapabilities, BackendKind, CoreError, ExecutionOutcome, InputAction,
    InputBackend, MouseButton, OperationMode, SideEffectReport, VerificationStatus, WindowInfo,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt, InputFocus, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

use crate::x11_window::X11Client;

static NEXT_DISPLAY_HINT: OnceLock<Mutex<u32>> = OnceLock::new();

/// Virtual X11 display server kind for Linux isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualDisplayKind {
    /// Headless virtual framebuffer (`Xvfb`) — ideal for background / CI / multi-agent isolation.
    Xvfb,
    /// Nested X11 window (`Xephyr`) — allows humans to watch or inspect an isolated agent desktop.
    Xephyr,
}

impl VirtualDisplayKind {
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Xvfb => "Xvfb",
            Self::Xephyr => "Xephyr",
        }
    }
}

/// Configuration for launching a managed isolated virtual display.
#[derive(Debug, Clone)]
pub struct VirtualDisplayConfig {
    pub kind: VirtualDisplayKind,
    pub width: u16,
    pub height: u16,
    pub depth: u8,
    pub display_num: Option<u32>,
    pub title: Option<String>,
}

impl Default for VirtualDisplayConfig {
    fn default() -> Self {
        Self {
            kind: VirtualDisplayKind::Xvfb,
            width: 1280,
            height: 800,
            depth: 24,
            display_num: None,
            title: Some("crunch-mouse isolated display".into()),
        }
    }
}

/// Finds an unused X11 display number in `[start, end]` by checking `/tmp/.X<n>-lock`
/// and `/tmp/.X11-unix/X<n>`.
pub fn find_free_display_number(start: u32, end: u32) -> Option<u32> {
    if start > end {
        return None;
    }
    let span = end - start + 1;
    let lock = NEXT_DISPLAY_HINT.get_or_init(|| Mutex::new(start));
    let mut hint = lock.lock().unwrap_or_else(|e| e.into_inner());
    let base = (*hint).clamp(start, end);
    for offset in 0..span {
        let candidate = start + ((base - start + offset) % span);
        let lock_path = format!("/tmp/.X{candidate}-lock");
        let sock_path = format!("/tmp/.X11-unix/X{candidate}");
        if !Path::new(&lock_path).exists() && !Path::new(&sock_path).exists() {
            *hint = if candidate >= end { start } else { candidate + 1 };
            return Some(candidate);
        }
    }
    None
}

/// Owned child process running an isolated `Xvfb` or `Xephyr` display server.
///
/// Automatically terminates and reaps the display server process on `Drop` so no orphaned
/// virtual X servers leak after agent shutdown or test completion.
pub struct VirtualDisplaySession {
    kind: VirtualDisplayKind,
    display: String,
    child: Mutex<Option<Child>>,
}

impl VirtualDisplaySession {
    pub fn start(config: VirtualDisplayConfig) -> Result<Self, String> {
        let num = match config.display_num {
            Some(n) => n,
            None => find_free_display_number(99, 250)
                .ok_or_else(|| "no free X11 display number available in 99..=250".to_string())?,
        };
        let display = format!(":{num}");
        let mut cmd = Command::new(config.kind.binary_name());
        match config.kind {
            VirtualDisplayKind::Xvfb => {
                cmd.arg(&display)
                    .arg("-screen")
                    .arg("0")
                    .arg(format!("{}x{}x{}", config.width, config.height, config.depth))
                    .arg("-nolisten")
                    .arg("tcp")
                    .arg("-ac");
            }
            VirtualDisplayKind::Xephyr => {
                cmd.arg(&display)
                    .arg("-screen")
                    .arg(format!("{}x{}", config.width, config.height))
                    .arg("-nolisten")
                    .arg("tcp")
                    .arg("-ac");
                if let Some(ref title) = config.title {
                    cmd.arg("-title").arg(title);
                }
            }
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to launch {} on '{}': {e}",
                config.kind.binary_name(),
                display
            )
        })?;

        // Wait until the isolated X server accepts connections (up to 5s).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "{} exited prematurely on '{}' with status {}",
                    config.kind.binary_name(),
                    display,
                    status
                ));
            }
            if RustConnection::connect(Some(display.as_str())).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "timed out waiting for {} on '{}' to accept X11 connections",
                    config.kind.binary_name(),
                    display
                ));
            }
            thread::sleep(Duration::from_millis(40));
        }

        Ok(Self {
            kind: config.kind,
            display,
            child: Mutex::new(Some(child)),
        })
    }

    pub fn kind(&self) -> VirtualDisplayKind {
        self.kind
    }

    pub fn display_name(&self) -> &str {
        &self.display
    }

    /// Launches a child application isolated inside this virtual display (`DISPLAY=<self>`).
    pub fn spawn_app(&self, program: &str, args: &[&str]) -> std::io::Result<Child> {
        Command::new(program)
            .args(args)
            .env("DISPLAY", &self.display)
            .env_remove("WAYLAND_DISPLAY")
            .spawn()
    }
}

impl Drop for VirtualDisplaySession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Tracks managed and explicitly registered isolated virtual displays.
///
/// Guarantees that `XTest` input injection can ONLY ever execute against a display
/// explicitly verified as isolated — never against the human's shared desktop `DISPLAY`.
#[derive(Default)]
pub struct VirtualDisplayRegistry {
    managed: RwLock<HashMap<String, Arc<VirtualDisplaySession>>>,
    external_isolated: RwLock<HashSet<String>>,
}

impl VirtualDisplayRegistry {
    pub fn new() -> Self {
        let reg = Self::default();
        if let Ok(env_disp) = std::env::var("CRUNCH_MOUSE_ISOLATED_DISPLAY") {
            let trimmed = env_disp.trim();
            if !trimmed.is_empty() {
                reg.register_external_isolated(trimmed);
            }
        }
        reg
    }

    /// Starts a new managed `Xvfb` / `Xephyr` display and registers it as isolated.
    pub fn start_display(
        &self,
        config: VirtualDisplayConfig,
    ) -> Result<Arc<VirtualDisplaySession>, String> {
        let session = Arc::new(VirtualDisplaySession::start(config)?);
        let name = session.display_name().to_string();
        self.managed.write().unwrap().insert(name, Arc::clone(&session));
        Ok(session)
    }

    /// Registers an already-running external isolated display (e.g. from `CRUNCH_MOUSE_ISOLATED_DISPLAY`).
    pub fn register_external_isolated(&self, display: &str) {
        let trimmed = display.trim();
        if !trimmed.is_empty() {
            self.external_isolated
                .write()
                .unwrap()
                .insert(trimmed.to_string());
        }
    }

    /// Stops and unregisters a managed virtual display.
    pub fn stop_display(&self, display: &str) -> bool {
        self.managed.write().unwrap().remove(display).is_some()
    }

    /// Returns true ONLY when `display` is a managed or explicitly registered isolated display.
    pub fn is_isolated(&self, display: &str) -> bool {
        let trimmed = display.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.managed.read().unwrap().contains_key(trimmed)
            || self.external_isolated.read().unwrap().contains(trimmed)
    }

    /// Lists all active isolated display names.
    pub fn list_isolated_displays(&self) -> Vec<String> {
        let mut set: HashSet<String> = self.managed.read().unwrap().keys().cloned().collect();
        set.extend(self.external_isolated.read().unwrap().iter().cloned());
        let mut out: Vec<String> = set.into_iter().collect();
        out.sort();
        out
    }
}

/// Isolated virtual-display input backend (`BackendKind::VirtualDisplayInput`) powered by XTest.
///
/// Strictly refuses to operate on non-isolated shared desktops so `STRICT_ISOLATED` guarantees
/// (zero physical mouse or focus interference for the human) can never be violated.
pub struct VirtualDisplayInputBackend {
    active_display: Arc<RwLock<Option<String>>>,
    registry: Arc<VirtualDisplayRegistry>,
}

impl VirtualDisplayInputBackend {
    pub fn new(
        active_display: Arc<RwLock<Option<String>>>,
        registry: Arc<VirtualDisplayRegistry>,
    ) -> Self {
        Self {
            active_display,
            registry,
        }
    }

    /// Verifies that `active_display` is registered as isolated and contains `window`.
    fn verified_isolated_display(&self, window: &WindowInfo) -> Result<(String, X11Client), CoreError> {
        let disp = self
            .active_display
            .read()
            .unwrap()
            .clone()
            .filter(|d| !d.is_empty())
            .ok_or_else(|| CoreError::NoCompatibleBackend {
                reason: "no isolated virtual display is attached; start Xvfb/Xephyr or set CRUNCH_MOUSE_ISOLATED_DISPLAY".into(),
            })?;

        if !self.registry.is_isolated(&disp) {
            return Err(CoreError::ModeViolation {
                mode: OperationMode::StrictIsolated,
                operation: "xtest_input".into(),
                reason: format!(
                    "display '{disp}' is a shared human desktop, not an isolated virtual display; XTest is forbidden on shared desktops (use AT-SPI2, CDP, AppAdapter, or an Xvfb/Xephyr virtual display)"
                ),
            });
        }

        let client = X11Client::connect(Some(&disp)).map_err(|e| CoreError::BackendExecutionFailed {
            backend: "virtual_display_input".into(),
            message: e,
        })?;

        let xwin = u32::try_from(window.native_id()).map_err(|_| CoreError::WindowNotFound {
            window_id: window.window_id,
        })?;
        if !client.is_window_alive(xwin) {
            return Err(CoreError::WindowNotFound {
                window_id: window.window_id,
            });
        }

        Ok((disp, client))
    }

    /// Safely releases held buttons/keys on an isolated virtual display during emergency stop.
    pub fn release_held_inputs(&self, buttons: &[MouseButton], keys: &[String]) {
        let Some(disp) = self.active_display.read().unwrap().clone() else {
            return;
        };
        if !self.registry.is_isolated(&disp) {
            return;
        }
        let Ok(client) = X11Client::connect(Some(&disp)) else {
            return;
        };
        for &btn in buttons {
            let code = x11_mouse_button(btn);
            let _ = client
                .conn
                .xtest_fake_input(BUTTON_RELEASE_EVENT, code, 0, x11rb::NONE, 0, 0, 0);
        }
        if !keys.is_empty() {
            if let Ok(km) = X11Keymap::load(&client) {
                for key in keys {
                    if let Some((kc, _)) = km.resolve_key_name(key) {
                        let _ = client
                            .conn
                            .xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
                    }
                }
            }
        }
        let _ = client.conn.flush();
    }
}

impl InputBackend for VirtualDisplayInputBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::VirtualDisplayInput
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let isolated_disp = self
            .active_display
            .read()
            .unwrap()
            .clone()
            .filter(|d| self.registry.is_isolated(d));
        if let Some(disp) = isolated_disp {
            BackendCapabilities {
                kind: BackendKind::VirtualDisplayInput,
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
                supports_unicode_text: false,
                supports_background_window: true,
                notes: vec![format!(
                    "Isolated virtual display '{disp}' active: XTest input is 100% isolated from human physical mouse & focus"
                )],
            }
        } else {
            BackendCapabilities {
                kind: BackendKind::VirtualDisplayInput,
                supported_ops: Vec::new(),
                non_interfering: true,
                supports_unicode_text: false,
                supports_background_window: true,
                notes: vec![
                    "No isolated Xvfb/Xephyr virtual display attached; XTest is strictly blocked on shared human desktops".into(),
                ],
            }
        }
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        let start = Instant::now();
        let (_disp, client) = self.verified_isolated_display(window)?;
        let root = client.root;
        let xwin = u32::try_from(window.native_id()).map_err(|_| CoreError::WindowNotFound {
            window_id: window.window_id,
        })?;

        let focus_isolated_window = || -> Result<(), CoreError> {
            // Safe because `verified_isolated_display` guarantees this is an isolated virtual X server,
            // never the human's shared desktop. Required on WM-less servers like bare Xvfb.
            let _ = client.conn.set_input_focus(InputFocus::PARENT, xwin, 0u32);
            if let Ok(c) = client.conn.get_input_focus() {
                let _ = c.reply();
            }
            Ok(())
        };

        let to_root_xy = |cx: i32, cy: i32| -> (i16, i16) {
            let rx = (window.client_rect.left + cx).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            let ry = (window.client_rect.top + cy).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            (rx as i16, ry as i16)
        };

        let send_motion = |x: i16, y: i16| -> Result<(), CoreError> {
            client
                .conn
                .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0)
                .map_err(|e| xtest_err(format!("motion failed: {e}")))?;
            Ok(())
        };
        let send_btn = |press: bool, code: u8, _x: i16, _y: i16| -> Result<(), CoreError> {
            let ev = if press {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            };
            // Per XTest spec, root/rootX/rootY must be None/0 for button & key events.
            client
                .conn
                .xtest_fake_input(ev, code, 0, x11rb::NONE, 0, 0, 0)
                .map_err(|e| xtest_err(format!("button failed: {e}")))?
                .check()
                .map_err(|e| xtest_err(format!("button XTest rejected: {e}")))?;
            Ok(())
        };
        let send_key = |press: bool, kc: u8| -> Result<(), CoreError> {
            let ev = if press {
                KEY_PRESS_EVENT
            } else {
                KEY_RELEASE_EVENT
            };
            client
                .conn
                .xtest_fake_input(ev, kc, 0, x11rb::NONE, 0, 0, 0)
                .map_err(|e| xtest_err(format!("key failed: {e}")))?
                .check()
                .map_err(|e| xtest_err(format!("key XTest rejected: {e}")))?;
            Ok(())
        };

        let evidence = match action {
            InputAction::Move { x, y } => {
                let (rx, ry) = to_root_xy(*x, *y);
                send_motion(rx, ry)?;
                "virtual_display_xtest_move".to_string()
            }
            InputAction::Click { x, y, button } => {
                let (rx, ry) = to_root_xy(*x, *y);
                let code = x11_mouse_button(*button);
                send_motion(rx, ry)?;
                send_btn(true, code, rx, ry)?;
                send_btn(false, code, rx, ry)?;
                "virtual_display_xtest_click".to_string()
            }
            InputAction::DoubleClick { x, y, button } => {
                let (rx, ry) = to_root_xy(*x, *y);
                let code = x11_mouse_button(*button);
                send_motion(rx, ry)?;
                for _ in 0..2 {
                    send_btn(true, code, rx, ry)?;
                    send_btn(false, code, rx, ry)?;
                }
                "virtual_display_xtest_double_click".to_string()
            }
            InputAction::MouseDown { x, y, button } => {
                let (rx, ry) = to_root_xy(*x, *y);
                let code = x11_mouse_button(*button);
                send_motion(rx, ry)?;
                send_btn(true, code, rx, ry)?;
                "virtual_display_xtest_mouse_down".to_string()
            }
            InputAction::MouseUp { x, y, button } => {
                let (rx, ry) = to_root_xy(*x, *y);
                let code = x11_mouse_button(*button);
                send_motion(rx, ry)?;
                send_btn(false, code, rx, ry)?;
                "virtual_display_xtest_mouse_up".to_string()
            }
            InputAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
            } => {
                let n = (*steps).clamp(2, 60);
                let code = x11_mouse_button(*button);
                let (sx, sy) = to_root_xy(*from_x, *from_y);
                send_motion(sx, sy)?;
                send_btn(true, code, sx, sy)?;
                for s in 1..=n {
                    let t = f64::from(s) / f64::from(n);
                    let cx = *from_x + (f64::from(*to_x - *from_x) * t).round() as i32;
                    let cy = *from_y + (f64::from(*to_y - *from_y) * t).round() as i32;
                    let (rx, ry) = to_root_xy(cx, cy);
                    send_motion(rx, ry)?;
                    let _ = client.conn.flush();
                    thread::sleep(Duration::from_millis(2));
                }
                let (ex, ey) = to_root_xy(*to_x, *to_y);
                send_btn(false, code, ex, ey)?;
                "virtual_display_xtest_drag".to_string()
            }
            InputAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (rx, ry) = to_root_xy(*x, *y);
                send_motion(rx, ry)?;
                let v_notches = ((*delta_y).abs() / 120).max(if *delta_y != 0 { 1 } else { 0 }).min(20);
                if *delta_y != 0 {
                    // X11 wheel: button 4 = scroll up (+delta_y), button 5 = scroll down (-delta_y)
                    let code = if *delta_y > 0 { 4 } else { 5 };
                    for _ in 0..v_notches {
                        send_btn(true, code, rx, ry)?;
                        send_btn(false, code, rx, ry)?;
                    }
                }
                let h_notches = ((*delta_x).abs() / 120).max(if *delta_x != 0 { 1 } else { 0 }).min(20);
                if *delta_x != 0 {
                    let code = if *delta_x < 0 { 6 } else { 7 };
                    for _ in 0..h_notches {
                        send_btn(true, code, rx, ry)?;
                        send_btn(false, code, rx, ry)?;
                    }
                }
                "virtual_display_xtest_scroll".to_string()
            }
            InputAction::TypeText { text, .. } => {
                focus_isolated_window()?;
                let km = X11Keymap::load(&client)?;
                let shift_kc = km.resolve_key_name("SHIFT").map(|(kc, _)| kc);
                for ch in text.chars() {
                    let Some((kc, need_shift)) = km.resolve_char(ch) else {
                        return Err(xtest_err(format!(
                            "character '{ch}' has no X11 keymap entry on isolated display; use CDP/AT-SPI2 for non-ASCII Unicode text"
                        )));
                    };
                    if need_shift {
                        if let Some(skc) = shift_kc {
                            send_key(true, skc)?;
                        }
                    }
                    send_key(true, kc)?;
                    send_key(false, kc)?;
                    if need_shift {
                        if let Some(skc) = shift_kc {
                            send_key(false, skc)?;
                        }
                    }
                }
                "virtual_display_xtest_type_text".to_string()
            }
            InputAction::PressKey { key, modifiers } => {
                focus_isolated_window()?;
                let km = X11Keymap::load(&client)?;
                let (main_kc, _) = km
                    .resolve_key_name(key)
                    .ok_or_else(|| xtest_err(format!("unknown X11 key '{key}'")))?;
                let mut mod_kcs = Vec::with_capacity(modifiers.len());
                for m in modifiers {
                    let (mkc, _) = km
                        .resolve_key_name(m)
                        .ok_or_else(|| xtest_err(format!("unknown X11 modifier '{m}'")))?;
                    mod_kcs.push(mkc);
                }
                for &mkc in &mod_kcs {
                    send_key(true, mkc)?;
                }
                send_key(true, main_kc)?;
                send_key(false, main_kc)?;
                for &mkc in mod_kcs.iter().rev() {
                    send_key(false, mkc)?;
                }
                "virtual_display_xtest_press_key".to_string()
            }
            InputAction::KeyDown { key } => {
                focus_isolated_window()?;
                let km = X11Keymap::load(&client)?;
                let (kc, _) = km
                    .resolve_key_name(key)
                    .ok_or_else(|| xtest_err(format!("unknown X11 key '{key}'")))?;
                send_key(true, kc)?;
                "virtual_display_xtest_key_down".to_string()
            }
            InputAction::KeyUp { key } => {
                focus_isolated_window()?;
                let km = X11Keymap::load(&client)?;
                let (kc, _) = km
                    .resolve_key_name(key)
                    .ok_or_else(|| xtest_err(format!("unknown X11 key '{key}'")))?;
                send_key(false, kc)?;
                "virtual_display_xtest_key_up".to_string()
            }
            InputAction::InvokeElement { .. } => {
                return Err(CoreError::NoCompatibleBackend {
                    reason: "VirtualDisplayInput does not handle invoke_element; use AT-SPI2 or CDP".into(),
                });
            }
        };

        client
            .conn
            .flush()
            .map_err(|e| xtest_err(format!("X11 flush failed: {e}")))?;

        Ok(ExecutionOutcome {
            backend: BackendKind::VirtualDisplayInput,
            dispatched: true,
            verification: VerificationStatus::Unverified {
                reason: format!("{evidence} dispatched inside isolated virtual display"),
            },
            side_effects: SideEffectReport {
                moved_physical_cursor: false,
                changed_foreground_window: false,
                modified_clipboard: false,
                dispatched_to_target: true,
                may_have_executed: true,
                focus_warning: None,
            },
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            diff: None,
        })
    }
}

fn xtest_err(msg: impl Into<String>) -> CoreError {
    CoreError::BackendExecutionFailed {
        backend: "virtual_display_input".into(),
        message: msg.into(),
    }
}

fn x11_mouse_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

struct X11Keymap {
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
}

impl X11Keymap {
    fn load(client: &X11Client) -> Result<Self, CoreError> {
        let setup = client.conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = client
            .conn
            .get_keyboard_mapping(min_kc, count)
            .map_err(|e| xtest_err(format!("get_keyboard_mapping send: {e}")))?
            .reply()
            .map_err(|e| xtest_err(format!("get_keyboard_mapping reply: {e}")))?;
        Ok(Self {
            min_keycode: min_kc,
            keysyms_per_keycode: usize::from(reply.keysyms_per_keycode).max(1),
            keysyms: reply.keysyms,
        })
    }

    fn lookup_keysym(&self, target: u32) -> Option<(u8, bool)> {
        let per = self.keysyms_per_keycode;
        let num_codes = self.keysyms.len() / per;
        for idx in 0..num_codes {
            let base = idx * per;
            if self.keysyms[base] == target {
                return Some((self.min_keycode.saturating_add(idx as u8), false));
            }
            if per > 1 && self.keysyms[base + 1] == target {
                return Some((self.min_keycode.saturating_add(idx as u8), true));
            }
        }
        None
    }

    fn resolve_char(&self, ch: char) -> Option<(u8, bool)> {
        let sym = match ch {
            '\n' | '\r' => 0xFF0D, // XK_Return
            '\t' => 0xFF09,        // XK_Tab
            c if (0x20..=0x7E).contains(&(c as u32)) => c as u32,
            _ => return None,
        };
        self.lookup_keysym(sym)
    }

    fn resolve_key_name(&self, key: &str) -> Option<(u8, bool)> {
        let upper = key.trim().to_ascii_uppercase();
        let sym: u32 = match upper.as_str() {
            "ENTER" | "RETURN" => 0xFF0D,
            "ESC" | "ESCAPE" => 0xFF1B,
            "TAB" => 0xFF09,
            "BACKSPACE" | "BACK" => 0xFF08,
            "SPACE" | " " => 0x0020,
            "DELETE" | "DEL" => 0xFFFF,
            "INSERT" | "INS" => 0xFF63,
            "HOME" => 0xFF50,
            "END" => 0xFF57,
            "PAGEUP" | "PGUP" => 0xFF55,
            "PAGEDOWN" | "PGDN" => 0xFF56,
            "UP" | "ARROWUP" => 0xFF52,
            "DOWN" | "ARROWDOWN" => 0xFF54,
            "LEFT" | "ARROWLEFT" => 0xFF51,
            "RIGHT" | "ARROWRIGHT" => 0xFF53,
            "CTRL" | "CONTROL" => 0xFFE3, // XK_Control_L
            "ALT" | "MENU" => 0xFFE9,     // XK_Alt_L
            "SHIFT" => 0xFFE1,            // XK_Shift_L
            "META" | "SUPER" | "WIN" => 0xFFEB,
            "F1" => 0xFFBE,
            "F2" => 0xFFBF,
            "F3" => 0xFFC0,
            "F4" => 0xFFC1,
            "F5" => 0xFFC2,
            "F6" => 0xFFC3,
            "F7" => 0xFFC4,
            "F8" => 0xFFC5,
            "F9" => 0xFFC6,
            "F10" => 0xFFC7,
            "F11" => 0xFFC8,
            "F12" => 0xFFC9,
            s if s.len() == 1 => {
                let ch = s.chars().next()?.to_ascii_lowercase();
                if (0x20..=0x7E).contains(&(ch as u32)) {
                    ch as u32
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        self.lookup_keysym(sym)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crunch_mouse_core::{RectI32, WindowId};

    fn dummy_window() -> WindowInfo {
        let wid = WindowId::from_native(0x100, 1234, 5678);
        WindowInfo {
            window_id: wid,
            canonical_id: wid.canonical_with_prefix("x11"),
            hwnd: wid.native_id(),
            pid: wid.pid,
            process_start_time_100ns: wid.process_start_time_100ns,
            app_name: "test".into(),
            title: "Test".into(),
            class_name: "Test".into(),
            window_rect: RectI32::new(0, 0, 400, 300),
            client_rect: RectI32::new(0, 0, 400, 300),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![],
            is_elevated: Some(false),
        }
    }

    #[test]
    fn non_isolated_shared_display_strictly_blocks_xtest() {
        let registry = Arc::new(VirtualDisplayRegistry::default());
        let active = Arc::new(RwLock::new(Some(":0".to_string())));
        let backend = VirtualDisplayInputBackend::new(active, registry);
        let win = dummy_window();

        let caps = backend.capabilities(&win);
        assert!(
            caps.supported_ops.is_empty(),
            "shared desktop :0 must never expose XTest ops"
        );

        let err = backend
            .execute(
                &win,
                &InputAction::Click {
                    x: 10,
                    y: 10,
                    button: MouseButton::Left,
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, CoreError::ModeViolation { .. }),
            "shared desktop XTest attempt must be rejected with ModeViolation, got: {err:?}"
        );
    }

    #[test]
    fn registry_tracks_external_isolated_displays() {
        let reg = VirtualDisplayRegistry::default();
        assert!(!reg.is_isolated(":0"));
        assert!(!reg.is_isolated(":99"));
        reg.register_external_isolated(":99");
        assert!(reg.is_isolated(":99"));
        assert!(!reg.is_isolated(":0"));
        assert_eq!(reg.list_isolated_displays(), vec![":99".to_string()]);
    }
}
