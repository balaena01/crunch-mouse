use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{CursorColor, CursorStatus, EngineState, PointI32, VirtualCursor};
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
    RegisterClassExW, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dpi::init_dpi_awareness;
use crate::window_discovery::{hwnd_to_u64, is_point_occluded_for_window, u64_to_hwnd};

const SURFACE_W: i32 = 340;
const SURFACE_H: i32 = 124;
const HOTSPOT_X: i32 = 32;
const HOTSPOT_Y: i32 = 32;
const RIPPLE_DURATION_MS: u64 = 350;
const BADGE_SIZE: usize = 24;

/// Cached circular-clipped 24x24 RGBA portrait icon loaded from PNG (FR-003 / Phase 3).
struct CachedBadge {
    size: usize,
    /// Straight RGBA8 pixels (`size * size * 4`, circular mask baked into alpha).
    rgba: Vec<u8>,
}

struct IconCache {
    entries: HashMap<String, Option<CachedBadge>>,
}

impl IconCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn get_or_load(&mut self, path: &str) -> Option<&CachedBadge> {
        if !self.entries.contains_key(path) {
            let loaded = load_circular_png_badge(path, BADGE_SIZE);
            // Bound cache memory cleanly.
            if self.entries.len() >= 64 {
                self.entries.clear();
            }
            self.entries.insert(path.to_string(), loaded);
        }
        self.entries.get(path).and_then(Option::as_ref)
    }
}

fn load_circular_png_badge(path: &str, target: usize) -> Option<CachedBadge> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let src_w = info.width as usize;
    let src_h = info.height as usize;
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let bpp = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        _ => return None,
    };

    let mut out = vec![0u8; target * target * 4];
    let center = (target as f64 - 1.0) * 0.5;
    let radius = (target as f64) * 0.5;

    for dy in 0..target {
        let sy = (dy * src_h) / target;
        for dx in 0..target {
            let dist = ((dx as f64 - center).powi(2) + (dy as f64 - center).powi(2)).sqrt();
            if dist > radius {
                continue;
            }
            let sx = (dx * src_w) / target;
            let si = (sy * src_w + sx) * bpp;
            if si + bpp > raw.len() {
                continue;
            }
            let (r, g, b, mut a) = match bpp {
                4 => (raw[si], raw[si + 1], raw[si + 2], raw[si + 3]),
                3 => (raw[si], raw[si + 1], raw[si + 2], 255),
                2 => (raw[si], raw[si], raw[si], raw[si + 1]),
                _ => (raw[si], raw[si], raw[si], 255),
            };
            // Soft anti-aliased edge on the circular portrait mask.
            if dist > radius - 1.0 {
                let edge = (radius - dist).clamp(0.0, 1.0);
                a = ((f64::from(a)) * edge).round() as u8;
            }
            let di = (dy * target + dx) * 4;
            out[di] = r;
            out[di + 1] = g;
            out[di + 2] = b;
            out[di + 3] = a;
        }
    }

    Some(CachedBadge {
        size: target,
        rgba: out,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OverlayStats {
    pub frames_rendered: u64,
    pub avg_frame_ms: f64,
    pub max_frame_ms: f64,
    pub p95_frame_ms: f64,
    pub visible_cursors: usize,
    pub occluded_hidden_cursors: usize,
}

enum OverlayCommand {
    SyncCursors(Vec<VirtualCursor>),
    Shutdown,
}

/// Manages transparent click-through virtual cursor overlays on a dedicated Win32 UI thread (FR-003).
pub struct OverlayManager {
    tx: mpsc::Sender<OverlayCommand>,
    stats: Arc<Mutex<OverlayStatsInternal>>,
    overlay_hwnds: Arc<Mutex<HashSet<u64>>>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct OverlayStatsInternal {
    frame_times_ms: Vec<f64>,
    frames_rendered: u64,
    visible_cursors: usize,
    occluded_hidden_cursors: usize,
}

impl OverlayStatsInternal {
    fn record_frame(&mut self, ms: f64) {
        self.frames_rendered += 1;
        if self.frame_times_ms.len() < 2048 {
            self.frame_times_ms.push(ms);
        }
    }

    fn snapshot(&self) -> OverlayStats {
        if self.frame_times_ms.is_empty() {
            return OverlayStats {
                frames_rendered: self.frames_rendered,
                avg_frame_ms: 0.0,
                max_frame_ms: 0.0,
                p95_frame_ms: 0.0,
                visible_cursors: self.visible_cursors,
                occluded_hidden_cursors: self.occluded_hidden_cursors,
            };
        }
        let mut sorted = self.frame_times_ms.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let sum: f64 = sorted.iter().sum();
        let avg = sum / sorted.len() as f64;
        let max = *sorted.last().unwrap_or(&0.0);
        let p95_idx = ((sorted.len() as f64) * 0.95).ceil() as usize;
        let p95 = sorted[p95_idx.saturating_sub(1).min(sorted.len() - 1)];
        OverlayStats {
            frames_rendered: self.frames_rendered,
            avg_frame_ms: avg,
            max_frame_ms: max,
            p95_frame_ms: p95,
            visible_cursors: self.visible_cursors,
            occluded_hidden_cursors: self.occluded_hidden_cursors,
        }
    }
}

impl OverlayManager {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let stats = Arc::new(Mutex::new(OverlayStatsInternal::default()));
        let overlay_hwnds = Arc::new(Mutex::new(HashSet::new()));
        let stats_clone = Arc::clone(&stats);
        let hwnds_clone = Arc::clone(&overlay_hwnds);

        let handle = thread::Builder::new()
            .name("crunch-mouse-overlay".into())
            .spawn(move || {
                run_overlay_loop(rx, stats_clone, hwnds_clone);
            })
            .ok();

        Self {
            tx,
            stats,
            overlay_hwnds,
            handle,
        }
    }

    pub fn sync_cursors(&self, cursors: Vec<VirtualCursor>) {
        let _ = self.tx.send(OverlayCommand::SyncCursors(cursors));
    }

    pub fn overlay_hwnds(&self) -> HashSet<u64> {
        self.overlay_hwnds
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn stats(&self) -> OverlayStats {
        self.stats
            .lock()
            .map(|g| g.snapshot())
            .unwrap_or_default()
    }
}

impl Drop for OverlayManager {
    fn drop(&mut self) {
        let _ = self.tx.send(OverlayCommand::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct CursorWindow {
    hwnd: HWND,
    shown: bool,
}

fn run_overlay_loop(
    rx: mpsc::Receiver<OverlayCommand>,
    stats: Arc<Mutex<OverlayStatsInternal>>,
    overlay_hwnds: Arc<Mutex<HashSet<u64>>>,
) {
    init_dpi_awareness();
    let class_name: Vec<u16> = "CrunchMouseOverlayClass\0".encode_utf16().collect();
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(overlay_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let mut windows_map: HashMap<String, CursorWindow> = HashMap::new();
    let mut icon_cache = IconCache::new();
    let mut latest_cursors: Vec<VirtualCursor> = Vec::new();
    let mut dirty = false;

    loop {
        // Drain any pending commands without busy-spinning.
        let has_active_ripple = latest_cursors.iter().any(|c| {
            c.visible
                && c.last_click_ms
                    .is_some_and(|t| EngineState::now_ms().saturating_sub(t) <= RIPPLE_DURATION_MS)
        });
        let timeout = if dirty || has_active_ripple {
            Duration::from_millis(16) // 60 FPS target when animating
        } else {
            Duration::from_millis(150) // Low CPU idle when nothing changes
        };

        match rx.recv_timeout(timeout) {
            Ok(OverlayCommand::SyncCursors(list)) => {
                latest_cursors = list;
                dirty = true;
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        OverlayCommand::SyncCursors(list) => latest_cursors = list,
                        OverlayCommand::Shutdown => {
                            cleanup_windows(&mut windows_map, &overlay_hwnds);
                            return;
                        }
                    }
                }
            }
            Ok(OverlayCommand::Shutdown) => {
                cleanup_windows(&mut windows_map, &overlay_hwnds);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cleanup_windows(&mut windows_map, &overlay_hwnds);
                return;
            }
        }

        // Pump any Win32 messages for our overlay windows.
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg) };
        }

        // Only repaint if state changed or an animation is active (keeps idle CPU near 0%).
        let now_ms = EngineState::now_ms();
        let animating = latest_cursors.iter().any(|c| {
            c.visible
                && c.last_click_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) <= RIPPLE_DURATION_MS)
        });

        if !dirty && !animating {
            continue;
        }
        dirty = false;

        // Destroy windows for removed cursors.
        let live_ids: HashSet<&str> = latest_cursors
            .iter()
            .map(|c| c.cursor_id.as_str())
            .collect();
        let to_remove: Vec<String> = windows_map
            .keys()
            .filter(|k| !live_ids.contains(k.as_str()))
            .cloned()
            .collect();
        for id in to_remove {
            if let Some(cw) = windows_map.remove(&id) {
                let raw = hwnd_to_u64(cw.hwnd);
                if let Ok(mut set) = overlay_hwnds.lock() {
                    set.remove(&raw);
                }
                let _ = unsafe { DestroyWindow(cw.hwnd) };
            }
        }

        let current_overlay_set: HashSet<u64> = windows_map
            .values()
            .map(|cw| hwnd_to_u64(cw.hwnd))
            .collect();

        let mut visible_count = 0usize;
        let mut occluded_count = 0usize;

        for cursor in &latest_cursors {
            let frame_start = Instant::now();

            // Check occlusion / hidden target window rule (FR-003).
            let should_show = if !cursor.visible {
                false
            } else if let Some(target_win) = cursor.target_window {
                let target_hwnd = u64_to_hwnd(target_win.hwnd);
                let occluded = is_point_occluded_for_window(
                    target_hwnd,
                    cursor.position,
                    &current_overlay_set,
                );
                if occluded {
                    occluded_count += 1;
                }
                !occluded
            } else {
                true
            };

            let cw = windows_map
                .entry(cursor.cursor_id.clone())
                .or_insert_with(|| {
                    let hwnd = create_overlay_hwnd(&class_name, hinstance.into());
                    let raw = hwnd_to_u64(hwnd);
                    if let Ok(mut set) = overlay_hwnds.lock() {
                        set.insert(raw);
                    }
                    CursorWindow { hwnd, shown: false }
                });

            if cw.hwnd.0.is_null() {
                continue;
            }

            if !should_show {
                if cw.shown {
                    let _ = unsafe { ShowWindow(cw.hwnd, SW_HIDE) };
                    cw.shown = false;
                }
                continue;
            }

            visible_count += 1;
            render_cursor_window(cw.hwnd, cursor, now_ms, &mut icon_cache);
            let flags = if cw.shown {
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE
            } else {
                cw.shown = true;
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW
            };
            let _ = unsafe { SetWindowPos(cw.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags) };

            let elapsed_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
            if let Ok(mut st) = stats.lock() {
                st.record_frame(elapsed_ms);
            }
        }

        if let Ok(mut st) = stats.lock() {
            st.visible_cursors = visible_count;
            st.occluded_hidden_cursors = occluded_count;
        }
    }
}

fn cleanup_windows(
    windows_map: &mut HashMap<String, CursorWindow>,
    overlay_hwnds: &Arc<Mutex<HashSet<u64>>>,
) {
    for (_, cw) in windows_map.drain() {
        let _ = unsafe { DestroyWindow(cw.hwnd) };
    }
    if let Ok(mut set) = overlay_hwnds.lock() {
        set.clear();
    }
}

fn create_overlay_hwnd(
    class_name: &[u16],
    hinstance: windows::Win32::Foundation::HINSTANCE,
) -> HWND {
    let ex_style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
    unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            SURFACE_W,
            SURFACE_H,
            HWND::default(),
            None,
            hinstance,
            None,
        )
    }
    .unwrap_or_default()
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn render_cursor_window(
    hwnd: HWND,
    cursor: &VirtualCursor,
    now_ms: u64,
    icon_cache: &mut IconCache,
) {
    let mut canvas = PixelCanvas::new(SURFACE_W as usize, SURFACE_H as usize);

    // 1. Click ripple animation if clicked recently.
    if let Some(click_ms) = cursor.last_click_ms {
        let dt = now_ms.saturating_sub(click_ms);
        if dt <= RIPPLE_DURATION_MS {
            let t = dt as f64 / RIPPLE_DURATION_MS as f64;
            let radius = 4.0 + t * 22.0;
            let alpha = ((1.0 - t) * 200.0) as u8;
            canvas.draw_circle_outline(
                HOTSPOT_X,
                HOTSPOT_Y,
                radius,
                CursorColor::rgba(cursor.color.r, cursor.color.g, cursor.color.b, alpha),
            );
        }
    }

    // 2. Drag path indicator if dragging.
    if let Some(ref drag) = cursor.dragging {
        let dx = (drag.origin.x - cursor.position.x)
            .clamp(-HOTSPOT_X + 4, SURFACE_W - HOTSPOT_X - 4);
        let dy = (drag.origin.y - cursor.position.y)
            .clamp(-HOTSPOT_Y + 4, SURFACE_H - HOTSPOT_Y - 4);
        canvas.draw_line(
            HOTSPOT_X + dx,
            HOTSPOT_Y + dy,
            HOTSPOT_X,
            HOTSPOT_Y,
            CursorColor::rgba(cursor.color.r, cursor.color.g, cursor.color.b, 200),
        );
    }

    // 3. Pointer arrow polygon with dark border + colored fill.
    canvas.draw_pointer(HOTSPOT_X, HOTSPOT_Y, cursor.color);

    // 4. Character badge + status + name/activity pill + optional task progress bar (Phase 3).
    let status_color = match cursor.status {
        CursorStatus::Idle => CursorColor::rgba(140, 220, 140, 240),
        CursorStatus::Working => CursorColor::rgba(80, 190, 255, 240),
        CursorStatus::Paused => CursorColor::rgba(255, 205, 70, 240),
        CursorStatus::PausedByHuman => CursorColor::rgba(255, 145, 50, 245),
        CursorStatus::Stopped => CursorColor::rgba(255, 80, 80, 240),
    };

    let display_name = cursor
        .character_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cursor.agent_id);
    let label = if let Some(pct) = cursor.task_progress {
        if cursor.activity_label.is_empty() {
            format!("{display_name} {pct}%")
        } else {
            format!("{display_name}: {} ({pct}%)", cursor.activity_label)
        }
    } else if cursor.activity_label.is_empty() {
        display_name.to_string()
    } else {
        format!("{display_name}: {}", cursor.activity_label)
    };
    let truncated: String = label.chars().take(32).collect();

    let badge_x = HOTSPOT_X + 16;
    let badge_y = HOTSPOT_Y + 10;
    let pill_x = badge_x + BADGE_SIZE as i32 + 4;
    let pill_y = badge_y + 2;
    let text_w = (truncated.len() as i32) * 6;
    let pill_w = (text_w + 22).clamp(56, SURFACE_W - pill_x - 4);
    let has_progress = cursor.task_progress.is_some();
    let pill_h = if has_progress { 24 } else { 19 };

    // Draw pill background & border.
    canvas.fill_rect(
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        CursorColor::rgba(20, 24, 34, 220),
    );
    canvas.stroke_rect(pill_x, pill_y, pill_w, pill_h, cursor.color);
    canvas.fill_circle(pill_x + 8, pill_y + 9, 4, status_color);
    canvas.draw_ascii_text(
        pill_x + 16,
        pill_y + 5,
        &truncated,
        CursorColor::rgba(245, 248, 255, 255),
    );

    // Optional progress bar inside the bottom of the pill.
    if let Some(pct) = cursor.task_progress {
        let bar_x = pill_x + 4;
        let bar_y = pill_y + pill_h - 6;
        let bar_w = (pill_w - 8).max(8);
        let fill_w = ((bar_w * i32::from(pct.min(100))) / 100).max(0);
        canvas.fill_rect(bar_x, bar_y, bar_w, 3, CursorColor::rgba(50, 58, 76, 220));
        if fill_w > 0 {
            canvas.fill_rect(bar_x, bar_y, fill_w, 3, cursor.color);
        }
    }

    // Draw 24x24 circular character PNG badge, or graceful colored monogram fallback.
    let badge_cx = badge_x + (BADGE_SIZE as i32) / 2;
    let badge_cy = badge_y + (BADGE_SIZE as i32) / 2;
    let badge_loaded = cursor
        .icon_path
        .as_deref()
        .and_then(|p| icon_cache.get_or_load(p));
    if let Some(badge) = badge_loaded {
        canvas.fill_circle(
            badge_cx,
            badge_cy,
            (BADGE_SIZE as i32) / 2 + 1,
            cursor.color,
        );
        canvas.blit_badge(badge_x, badge_y, badge);
    } else {
        canvas.fill_circle(
            badge_cx,
            badge_cy,
            (BADGE_SIZE as i32) / 2,
            CursorColor::rgba(28, 34, 48, 235),
        );
        canvas.draw_circle_outline(
            badge_cx,
            badge_cy,
            (BADGE_SIZE as f64) * 0.5,
            cursor.color,
        );
        let initial = display_name
            .chars()
            .next()
            .unwrap_or('A')
            .to_ascii_uppercase()
            .to_string();
        canvas.draw_ascii_text(
            badge_cx - 2,
            badge_cy - 3,
            &initial,
            CursorColor::rgba(255, 255, 255, 255),
        );
    }

    present_layered_dib(
        hwnd,
        PointI32::new(cursor.position.x - HOTSPOT_X, cursor.position.y - HOTSPOT_Y),
        &canvas,
    );
}

fn present_layered_dib(hwnd: HWND, dst_pos: PointI32, canvas: &PixelCanvas) {
    let screen_dc = unsafe { GetDC(HWND::default()) };
    if screen_dc.0.is_null() {
        return;
    }
    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.0.is_null() {
        let _ = unsafe { ReleaseDC(HWND::default(), screen_dc) };
        return;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: canvas.width as i32,
            biHeight: -(canvas.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut c_void = std::ptr::null_mut();
    if let Ok(dib) =
        unsafe { CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
    {
        if !bits.is_null() {
            let dst = unsafe {
                std::slice::from_raw_parts_mut(bits as *mut u8, canvas.bgra_premul.len())
            };
            dst.copy_from_slice(&canvas.bgra_premul);

            let old = unsafe { SelectObject(mem_dc, dib) };
            let pt_dst = POINT {
                x: dst_pos.x,
                y: dst_pos.y,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let size = SIZE {
                cx: canvas.width as i32,
                cy: canvas.height as i32,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = unsafe {
                UpdateLayeredWindow(
                    hwnd,
                    screen_dc,
                    Some(&pt_dst),
                    Some(&size),
                    mem_dc,
                    Some(&pt_src),
                    windows::Win32::Foundation::COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
            };
            unsafe {
                let _ = SelectObject(mem_dc, old);
            }
        }
        unsafe {
            let _ = DeleteObject(dib);
        }
    }

    unsafe {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
    }
}

/// Fast premultiplied-BGRA software canvas for sub-millisecond overlay rendering (no GPU required).
struct PixelCanvas {
    width: usize,
    height: usize,
    bgra_premul: Vec<u8>,
}

impl PixelCanvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            bgra_premul: vec![0u8; width * height * 4],
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, c: CursorColor) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || c.a == 0 {
            return;
        }
        let idx = (y as usize * self.width + x as usize) * 4;
        let sa = u32::from(c.a);
        let inv_sa = 255 - sa;
        let sb = (u32::from(c.b) * sa) / 255;
        let sg = (u32::from(c.g) * sa) / 255;
        let sr = (u32::from(c.r) * sa) / 255;

        let db = u32::from(self.bgra_premul[idx]);
        let dg = u32::from(self.bgra_premul[idx + 1]);
        let dr = u32::from(self.bgra_premul[idx + 2]);
        let da = u32::from(self.bgra_premul[idx + 3]);

        self.bgra_premul[idx] = (sb + (db * inv_sa) / 255).min(255) as u8;
        self.bgra_premul[idx + 1] = (sg + (dg * inv_sa) / 255).min(255) as u8;
        self.bgra_premul[idx + 2] = (sr + (dr * inv_sa) / 255).min(255) as u8;
        self.bgra_premul[idx + 3] = (sa + (da * inv_sa) / 255).min(255) as u8;
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: CursorColor) {
        for py in y..(y + h) {
            for px in x..(x + w) {
                self.blend_pixel(px, py, c);
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: CursorColor) {
        for px in x..(x + w) {
            self.blend_pixel(px, y, c);
            self.blend_pixel(px, y + h - 1, c);
        }
        for py in y..(y + h) {
            self.blend_pixel(x, py, c);
            self.blend_pixel(x + w - 1, py, c);
        }
    }

    fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, c: CursorColor) {
        let r2 = r * r;
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r2 {
                    self.blend_pixel(cx + dx, cy + dy, c);
                }
            }
        }
    }

    fn draw_circle_outline(&mut self, cx: i32, cy: i32, r: f64, c: CursorColor) {
        let ri = r.ceil() as i32 + 1;
        for dy in -ri..=ri {
            for dx in -ri..=ri {
                let dist = ((dx * dx + dy * dy) as f64).sqrt();
                if (dist - r).abs() <= 1.2 {
                    self.blend_pixel(cx + dx, cy + dy, c);
                }
            }
        }
    }

    fn draw_line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, c: CursorColor) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        for _ in 0..512 {
            self.blend_pixel(x0, y0, c);
            self.blend_pixel(x0 + 1, y0, c);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    /// Draws a crisp arrow pointer with dark outline + colored body.
    fn draw_pointer(&mut self, ox: i32, oy: i32, fill: CursorColor) {
        let outline = CursorColor::rgba(15, 18, 25, 255);
        for row in 0..18i32 {
            let max_col = if row <= 12 { row } else { 18 - row };
            for col in 0..=max_col {
                let is_border = col == 0 || col == max_col || row == 12 && col > 5;
                self.blend_pixel(ox + col, oy + row, if is_border { outline } else { fill });
            }
        }
    }

    /// Minimal built-in 5x7 ASCII bitmap font (no GDI font handles or alpha corruption).
    fn draw_ascii_text(&mut self, start_x: i32, start_y: i32, text: &str, c: CursorColor) {
        let mut x = start_x;
        for ch in text.chars() {
            let glyph = glyph_5x7(ch);
            for (row_idx, row_bits) in glyph.iter().enumerate() {
                for col_idx in 0..5 {
                    if (row_bits >> (4 - col_idx)) & 1 != 0 {
                        self.blend_pixel(x + col_idx, start_y + row_idx as i32, c);
                    }
                }
            }
            x += 6;
        }
    }

    fn blit_badge(&mut self, ox: i32, oy: i32, badge: &CachedBadge) {
        for y in 0..badge.size {
            for x in 0..badge.size {
                let i = (y * badge.size + x) * 4;
                let a = badge.rgba[i + 3];
                if a == 0 {
                    continue;
                }
                self.blend_pixel(
                    ox + x as i32,
                    oy + y as i32,
                    CursorColor::rgba(badge.rgba[i], badge.rgba[i + 1], badge.rgba[i + 2], a),
                );
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}
