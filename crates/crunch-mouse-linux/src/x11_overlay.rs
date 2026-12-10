use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::VirtualCursor;
use crunch_mouse_runtime::{OverlayHost, OverlayStats};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

const CURSOR_SIZE: u16 = 18;

enum OverlayCmd {
    Sync(Vec<VirtualCursor>),
    Shutdown,
}

/// Lightweight X11 click-through virtual cursor overlay using `override_redirect` +
/// `XShape` empty input region (`SK::INPUT`) so human mouse events pass straight through (FR-003).
pub struct X11OverlayManager {
    tx: mpsc::Sender<OverlayCmd>,
    overlay_ids: Arc<Mutex<HashSet<u64>>>,
    stats: Arc<Mutex<OverlayStats>>,
    handle: Option<JoinHandle<()>>,
}

impl X11OverlayManager {
    /// Starts the overlay thread for `display_name`. Returns `None` cleanly if X11 or
    /// the XShape extension is unavailable (e.g. headless Wayland / no DISPLAY).
    pub fn start(display_name: String) -> Option<Self> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name.as_str())).ok()?;
        let has_shape = conn
            .shape_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        if !has_shape {
            return None;
        }

        let (tx, rx) = mpsc::channel::<OverlayCmd>();
        let overlay_ids = Arc::new(Mutex::new(HashSet::new()));
        let stats = Arc::new(Mutex::new(OverlayStats::default()));
        let ids_c = Arc::clone(&overlay_ids);
        let stats_c = Arc::clone(&stats);

        let handle = thread::Builder::new()
            .name("crunch-mouse-x11-overlay".into())
            .spawn(move || {
                run_x11_overlay_loop(conn, screen_num, rx, ids_c, stats_c);
            })
            .ok()?;

        Some(Self {
            tx,
            overlay_ids,
            stats,
            handle: Some(handle),
        })
    }
}

impl OverlayHost for X11OverlayManager {
    fn sync_cursors(&self, cursors: Vec<VirtualCursor>) {
        let _ = self.tx.send(OverlayCmd::Sync(cursors));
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

impl Drop for X11OverlayManager {
    fn drop(&mut self) {
        let _ = self.tx.send(OverlayCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_x11_overlay_loop(
    conn: RustConnection,
    screen_num: usize,
    rx: mpsc::Receiver<OverlayCmd>,
    overlay_ids: Arc<Mutex<HashSet<u64>>>,
    stats: Arc<Mutex<OverlayStats>>,
) {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let mut windows: HashMap<String, Window> = HashMap::new();

    loop {
        let cmd = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        match cmd {
            OverlayCmd::Shutdown => break,
            OverlayCmd::Sync(cursors) => {
                let t0 = Instant::now();
                let active_ids: HashSet<String> =
                    cursors.iter().map(|c| c.cursor_id.clone()).collect();

                // Destroy removed cursors.
                let removed: Vec<String> = windows
                    .keys()
                    .filter(|k| !active_ids.contains(*k))
                    .cloned()
                    .collect();
                for key in removed {
                    if let Some(w) = windows.remove(&key) {
                        let _ = conn.destroy_window(w);
                    }
                }

                let mut visible_count = 0usize;
                for cur in &cursors {
                    let pixel = (u32::from(cur.color.r) << 16)
                        | (u32::from(cur.color.g) << 8)
                        | u32::from(cur.color.b);
                    let win = match windows.get(&cur.cursor_id).copied() {
                        Some(w) => w,
                        None => {
                            let Ok(wid) = conn.generate_id() else {
                                continue;
                            };
                            let aux = CreateWindowAux::new()
                                .background_pixel(pixel)
                                .border_pixel(0x00FF_FFFF)
                                .override_redirect(1);
                            if conn
                                .create_window(
                                    COPY_DEPTH_FROM_PARENT,
                                    wid,
                                    root,
                                    cur.position.x as i16,
                                    cur.position.y as i16,
                                    CURSOR_SIZE,
                                    CURSOR_SIZE,
                                    1,
                                    WindowClass::INPUT_OUTPUT,
                                    0,
                                    &aux,
                                )
                                .is_err()
                            {
                                continue;
                            }
                            let _ = conn.change_property(
                                PropMode::REPLACE,
                                wid,
                                AtomEnum::WM_CLASS,
                                AtomEnum::STRING,
                                8,
                                b"crunch-mouse\0CrunchMouseOverlay\0".len() as u32,
                                b"crunch-mouse\0CrunchMouseOverlay\0",
                            );
                            // Empty XShape input region makes the cursor window 100% click-through.
                            let _ = shape::rectangles(
                                &conn,
                                SO::SET,
                                SK::INPUT,
                                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                                wid,
                                0,
                                0,
                                &[],
                            );
                            windows.insert(cur.cursor_id.clone(), wid);
                            wid
                        }
                    };

                    if cur.visible {
                        visible_count += 1;
                        let cfg = ConfigureWindowAux::new()
                            .x(cur.position.x)
                            .y(cur.position.y)
                            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE);
                        let _ = conn.configure_window(win, &cfg);
                        let _ = conn.map_window(win);
                    } else {
                        let _ = conn.unmap_window(win);
                    }
                }
                let _ = conn.flush();

                if let Ok(mut ids) = overlay_ids.lock() {
                    ids.clear();
                    for &w in windows.values() {
                        ids.insert(u64::from(w));
                    }
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if let Ok(mut st) = stats.lock() {
                    st.frames_rendered += 1;
                    st.visible_cursors = visible_count;
                    if elapsed_ms > st.max_frame_ms {
                        st.max_frame_ms = elapsed_ms;
                    }
                    st.avg_frame_ms = if st.frames_rendered == 1 {
                        elapsed_ms
                    } else {
                        st.avg_frame_ms * 0.9 + elapsed_ms * 0.1
                    };
                    st.p95_frame_ms = st.max_frame_ms;
                }
            }
        }
    }

    for &w in windows.values() {
        let _ = conn.destroy_window(w);
    }
    let _ = conn.flush();
    if let Ok(mut ids) = overlay_ids.lock() {
        ids.clear();
    }
}
