#![cfg(target_os = "macos")]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{CursorColor, CursorStatus, VirtualCursor};
use crunch_mouse_runtime::{OverlayHost, OverlayStats};

use crate::ffi::{
    create_cg_image_from_premultiplied_rgba, has_gui_window_server_session, msg_send_id,
    msg_send_init_panel, msg_send_isize, msg_send_set_frame_display, msg_send_u8_isize,
    msg_send_void, msg_send_void_isize, msg_send_void_ptr, msg_send_void_u8, msg_send_void_usize,
    objc_autoreleasePoolPop, objc_autoreleasePoolPush, objc_class, objc_sel, pump_nsapp_once,
    CGDisplayBounds, CGImageRelease, CGMainDisplayID, CGPoint, CGRect, CGSize, ObjcId,
};
use crate::protocol::{
    decode_json_line, desktop_top_left_to_cocoa_rect, encode_json_line,
    render_cursor_rgba_premultiplied, select_helper_executable, OverlayHelperCommand,
    OverlayHelperEvent,
};

const NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY: isize = 1;
const NS_WINDOW_STYLE_MASK_BORDERLESS: usize = 0;
const NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL: usize = 1 << 7;
const NS_BACKING_STORE_BUFFERED: usize = 2;
const NS_FLOATING_WINDOW_LEVEL: isize = 3;
const NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;

const HELPER_START_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_STOP_TIMEOUT: Duration = Duration::from_millis(300);

/// Transparent click-through virtual cursor overlay host for macOS (FR-003).
///
/// Spawns `crunch-mouse macos-overlay-helper` as a dedicated child process so AppKit's
/// main-thread `NSPanel` event loop runs cleanly without `.app` bundles and without blocking
/// the parent MCP stdio server.
pub struct MacosOverlayManager {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    overlay_ids: Arc<Mutex<HashSet<u64>>>,
    stats: Arc<Mutex<OverlayStats>>,
    reader: Option<JoinHandle<()>>,
}

impl MacosOverlayManager {
    /// Starts the macOS transparent overlay helper subprocess.
    /// Returns `None` cleanly on headless CI runners (no WindowServer session) or if helper startup fails.
    pub fn start() -> Option<Self> {
        if !has_gui_window_server_session() {
            return None;
        }
        let current = std::env::current_exe().ok();
        let env_override = std::env::var_os("CRUNCH_MOUSE_HELPER_BIN");
        let exe = select_helper_executable(
            current.as_deref(),
            env_override.as_deref().map(Path::new),
        )?;

        let mut child = Command::new(exe)
            .arg("macos-overlay-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let overlay_ids = Arc::new(Mutex::new(HashSet::new()));
        let stats = Arc::new(Mutex::new(OverlayStats::default()));
        let ids_c = Arc::clone(&overlay_ids);
        let stats_c = Arc::clone(&stats);

        let (ready_tx, ready_rx) = mpsc::channel::<OverlayHelperEvent>();
        let reader = thread::Builder::new()
            .name("crunch-mouse-macos-overlay-reader".into())
            .spawn(move || {
                let mut br = BufReader::new(stdout);
                let mut line = String::new();
                let mut sent_ready = false;
                while let Ok(n) = br.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    if let Some(ev) = decode_json_line::<OverlayHelperEvent>(&line) {
                        match &ev {
                            OverlayHelperEvent::Ready {
                                window_ids,
                                stats: st,
                            }
                            | OverlayHelperEvent::State {
                                window_ids,
                                stats: st,
                            } => {
                                if let Ok(mut ids) = ids_c.lock() {
                                    ids.clear();
                                    ids.extend(window_ids.iter().copied());
                                }
                                if let Ok(mut guard) = stats_c.lock() {
                                    *guard = st.clone();
                                }
                            }
                            OverlayHelperEvent::Unavailable { .. } => {}
                        }
                        if !sent_ready {
                            sent_ready = true;
                            let _ = ready_tx.send(ev);
                        }
                    }
                    line.clear();
                }
                if let Ok(mut ids) = ids_c.lock() {
                    ids.clear();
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
            Some(OverlayHelperEvent::Ready { .. }) => Some(Self {
                stdin: Mutex::new(Some(stdin)),
                child: Mutex::new(Some(child)),
                overlay_ids,
                stats,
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

    fn send_command(&self, cmd: &OverlayHelperCommand) {
        let Some(line) = encode_json_line(cmd) else {
            return;
        };
        let Ok(mut guard) = self.stdin.lock() else {
            return;
        };
        let Some(stdin) = guard.as_mut() else {
            return;
        };
        if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
            let _ = guard.take();
        }
    }
}

impl OverlayHost for MacosOverlayManager {
    fn sync_cursors(&self, cursors: Vec<VirtualCursor>) {
        self.send_command(&OverlayHelperCommand::Sync { cursors });
    }

    fn overlay_window_ids(&self) -> HashSet<u64> {
        self.overlay_ids
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn stats(&self) -> OverlayStats {
        self.stats
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for MacosOverlayManager {
    fn drop(&mut self) {
        self.send_command(&OverlayHelperCommand::Shutdown);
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
        if let Ok(mut ids) = self.overlay_ids.lock() {
            ids.clear();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorVisualKey {
    agent_id: String,
    character_name: Option<String>,
    color: CursorColor,
    task_progress: Option<u8>,
    status: CursorStatus,
}

impl CursorVisualKey {
    fn from_cursor(c: &VirtualCursor) -> Self {
        Self {
            agent_id: c.agent_id.clone(),
            character_name: c.character_name.clone(),
            color: c.color,
            task_progress: c.task_progress,
            status: c.status,
        }
    }
}

struct PanelEntry {
    panel: ObjcId,
    window_id: u64,
    visual_key: Option<CursorVisualKey>,
}

fn emit_overlay_event(ev: &OverlayHelperEvent) {
    if let Some(line) = encode_json_line(ev) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

unsafe fn create_transparent_cursor_panel(rect: CGRect) -> Option<PanelEntry> {
    let panel_cls = objc_class(c"NSPanel");
    let alloc = msg_send_id(panel_cls, objc_sel(c"alloc"));
    if alloc.is_null() {
        return None;
    }
    let style_mask = NS_WINDOW_STYLE_MASK_BORDERLESS | NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL;
    let panel = msg_send_init_panel(
        alloc,
        objc_sel(c"initWithContentRect:styleMask:backing:defer:"),
        rect,
        style_mask,
        NS_BACKING_STORE_BUFFERED,
        0,
    );
    if panel.is_null() {
        return None;
    }

    let color_cls = objc_class(c"NSColor");
    let clear_color = msg_send_id(color_cls, objc_sel(c"clearColor"));
    msg_send_void_u8(panel, objc_sel(c"setIgnoresMouseEvents:"), 1);
    msg_send_void_u8(panel, objc_sel(c"setOpaque:"), 0);
    msg_send_void_u8(panel, objc_sel(c"setHasShadow:"), 0);
    msg_send_void_ptr(panel, objc_sel(c"setBackgroundColor:"), clear_color.cast::<c_void>());
    msg_send_void_isize(panel, objc_sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
    msg_send_void_usize(
        panel,
        objc_sel(c"setCollectionBehavior:"),
        NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
            | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
    );
    msg_send_void_u8(panel, objc_sel(c"setHidesOnDeactivate:"), 0);
    msg_send_void_u8(panel, objc_sel(c"setReleasedWhenClosed:"), 0);

    let view = msg_send_id(panel, objc_sel(c"contentView"));
    if !view.is_null() {
        msg_send_void_u8(view, objc_sel(c"setWantsLayer:"), 1);
    }

    let win_num = msg_send_isize(panel, objc_sel(c"windowNumber"));
    let window_id = u64::try_from(win_num).unwrap_or(0);
    Some(PanelEntry {
        panel,
        window_id,
        visual_key: None,
    })
}

unsafe fn update_panel_image(panel: ObjcId, cursor: &VirtualCursor) {
    let view = msg_send_id(panel, objc_sel(c"contentView"));
    if view.is_null() {
        return;
    }
    msg_send_void_u8(view, objc_sel(c"setWantsLayer:"), 1);
    let layer = msg_send_id(view, objc_sel(c"layer"));
    if layer.is_null() {
        return;
    }
    let (w, h, rgba) = render_cursor_rgba_premultiplied(cursor);
    if let Some(cg_img) = create_cg_image_from_premultiplied_rgba(w, h, &rgba) {
        msg_send_void_ptr(layer, objc_sel(c"setContents:"), cg_img.cast::<c_void>());
        CGImageRelease(cg_img);
    }
}

unsafe fn destroy_panel(entry: PanelEntry) {
    if !entry.panel.is_null() {
        msg_send_void_ptr(entry.panel, objc_sel(c"orderOut:"), ptr::null());
        msg_send_void(entry.panel, objc_sel(c"close"));
        msg_send_void(entry.panel, objc_sel(c"release"));
    }
}

fn primary_display_height() -> f64 {
    let main_id = unsafe { CGMainDisplayID() };
    if main_id == 0 {
        return 1080.0;
    }
    let bounds = unsafe { CGDisplayBounds(main_id) };
    if bounds.size.height > 0.0 {
        bounds.size.height
    } else {
        1080.0
    }
}

/// Entrypoint for hidden subcommand `crunch-mouse macos-overlay-helper`.
///
/// Runs on the helper process **main thread** using `NSApplication` Accessory policy +
/// borderless non-activating click-through `NSPanel` windows (no `.app` bundle required).
pub fn run_macos_overlay_helper() -> i32 {
    if !has_gui_window_server_session() {
        emit_overlay_event(&OverlayHelperEvent::Unavailable {
            reason: "no active macOS WindowServer GUI session (headless/CI)".into(),
        });
        return 0;
    }

    let app = unsafe {
        let pool = objc_autoreleasePoolPush();
        let app_cls = objc_class(c"NSApplication");
        let app = msg_send_id(app_cls, objc_sel(c"sharedApplication"));
        if !app.is_null() {
            let _ = msg_send_u8_isize(
                app,
                objc_sel(c"setActivationPolicy:"),
                NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY,
            );
            msg_send_void(app, objc_sel(c"finishLaunching"));
        }
        objc_autoreleasePoolPop(pool);
        app
    };
    if app.is_null() {
        emit_overlay_event(&OverlayHelperEvent::Unavailable {
            reason: "failed to initialize NSApplication for macOS overlay helper".into(),
        });
        return 0;
    }

    let (tx, rx) = mpsc::channel::<OverlayHelperCommand>();
    let _stdin_thread = thread::Builder::new()
        .name("crunch-mouse-macos-overlay-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut br = BufReader::new(stdin.lock());
            let mut line = String::new();
            loop {
                line.clear();
                match br.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(OverlayHelperCommand::Shutdown);
                        break;
                    }
                    Ok(_) => {
                        if let Some(cmd) = decode_json_line::<OverlayHelperCommand>(&line) {
                            let is_shutdown = matches!(cmd, OverlayHelperCommand::Shutdown);
                            if tx.send(cmd).is_err() || is_shutdown {
                                break;
                            }
                        }
                    }
                }
            }
        });

    let mut stats = OverlayStats::default();
    emit_overlay_event(&OverlayHelperEvent::Ready {
        window_ids: Vec::new(),
        stats: stats.clone(),
    });

    let mut panels: HashMap<String, PanelEntry> = HashMap::new();

    loop {
        let first_cmd = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                unsafe { pump_nsapp_once(app, 0.0) };
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut latest_cursors = match first_cmd {
            OverlayHelperCommand::Shutdown => break,
            OverlayHelperCommand::Sync { cursors } => cursors,
        };

        let mut should_shutdown = false;
        while let Ok(next_cmd) = rx.try_recv() {
            match next_cmd {
                OverlayHelperCommand::Shutdown => {
                    should_shutdown = true;
                    break;
                }
                OverlayHelperCommand::Sync { cursors } => {
                    latest_cursors = cursors;
                }
            }
        }
        if should_shutdown {
            break;
        }

        let t0 = Instant::now();
        let primary_h = primary_display_height();
        let active_ids: HashSet<String> = latest_cursors
            .iter()
            .map(|c| c.cursor_id.clone())
            .collect();

        let removed: Vec<String> = panels
            .keys()
            .filter(|k| !active_ids.contains(*k))
            .cloned()
            .collect();

        let pool = unsafe { objc_autoreleasePoolPush() };

        for key in removed {
            if let Some(entry) = panels.remove(&key) {
                unsafe { destroy_panel(entry) };
            }
        }

        let mut visible_count = 0usize;
        for cur in &latest_cursors {
            let (cx, cy, cw, ch) = desktop_top_left_to_cocoa_rect(cur.position, primary_h);
            let rect = CGRect {
                origin: CGPoint { x: cx, y: cy },
                size: CGSize {
                    width: cw,
                    height: ch,
                },
            };

            let entry = match panels.entry(cur.cursor_id.clone()) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let Some(created) = (unsafe { create_transparent_cursor_panel(rect) }) else {
                        continue;
                    };
                    v.insert(created)
                }
            };

            let visual_key = CursorVisualKey::from_cursor(cur);
            if entry.visual_key.as_ref() != Some(&visual_key) {
                unsafe { update_panel_image(entry.panel, cur) };
                entry.visual_key = Some(visual_key);
            }

            unsafe {
                msg_send_set_frame_display(entry.panel, objc_sel(c"setFrame:display:"), rect, 1);
                if cur.visible {
                    visible_count += 1;
                    msg_send_void(entry.panel, objc_sel(c"orderFrontRegardless"));
                    if entry.window_id == 0 {
                        let win_num = msg_send_isize(entry.panel, objc_sel(c"windowNumber"));
                        entry.window_id = u64::try_from(win_num).unwrap_or(0);
                    }
                } else {
                    msg_send_void_ptr(entry.panel, objc_sel(c"orderOut:"), ptr::null());
                }
            }
        }

        unsafe {
            objc_autoreleasePoolPop(pool);
            pump_nsapp_once(app, 0.0);
        }

        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        stats.frames_rendered += 1;
        stats.visible_cursors = visible_count;
        if elapsed_ms > stats.max_frame_ms {
            stats.max_frame_ms = elapsed_ms;
        }
        stats.avg_frame_ms = if stats.frames_rendered == 1 {
            elapsed_ms
        } else {
            stats.avg_frame_ms * 0.9 + elapsed_ms * 0.1
        };
        stats.p95_frame_ms = stats.max_frame_ms;

        let mut window_ids: Vec<u64> = panels
            .values()
            .map(|e| e.window_id)
            .filter(|&id| id > 0)
            .collect();
        window_ids.sort_unstable();
        emit_overlay_event(&OverlayHelperEvent::State {
            window_ids,
            stats: stats.clone(),
        });
    }

    let pool = unsafe { objc_autoreleasePoolPush() };
    for entry in panels.into_values() {
        unsafe { destroy_panel(entry) };
    }
    unsafe { objc_autoreleasePoolPop(pool) };
    0
}
