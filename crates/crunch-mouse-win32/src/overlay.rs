use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{CursorColor, CursorStatus, EngineState, PointI32, VirtualCursor};
use crunch_mouse_runtime::{OverlayHost, OverlayStats};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    GdiFlush, GetDC, GetStockObject, GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_GUI_FONT, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_BOLD,
    FW_SEMIBOLD, HDC, HFONT, HGDIOBJ, OUT_TT_PRECIS, TRANSPARENT,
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

const SURFACE_W: i32 = 380;
const SURFACE_H: i32 = 124;
const HOTSPOT_X: i32 = 32;
const HOTSPOT_Y: i32 = 32;
const RIPPLE_DURATION_MS: u64 = 350;
const BADGE_SIZE: usize = 24;
const LABEL_FONT_PX: i32 = 13;
const MONOGRAM_FONT_PX: i32 = 13;

/// Cached grayscale coverage mask rasterized from a Windows GDI Unicode font.
#[derive(Clone)]
struct TextMask {
    width: usize,
    height: usize,
    /// Per-pixel coverage (`0..=255`), blended onto premultiplied BGRA without corrupting alpha.
    alpha: Vec<u8>,
}

/// Offscreen GDI Unicode text rasterizer for transparent layered windows.
///
/// Renders white text on a black 32-bit DIB and extracts luminance coverage as an alpha mask
/// so `UpdateLayeredWindow` premultiplied alpha is never zeroed out by GDI text calls.
struct TextRasterizer {
    mem_dc: HDC,
    label_font: HFONT,
    label_font_owned: bool,
    monogram_font: HFONT,
    monogram_font_owned: bool,
    cache: HashMap<(String, bool, i32), TextMask>,
}

impl TextRasterizer {
    fn new() -> Option<Self> {
        let mem_dc = unsafe { CreateCompatibleDC(HDC::default()) };
        if mem_dc.0.is_null() {
            return None;
        }
        let (label_font, label_font_owned) = create_ui_font(LABEL_FONT_PX, FW_SEMIBOLD.0 as i32)?;
        let (monogram_font, monogram_font_owned) =
            create_ui_font(MONOGRAM_FONT_PX, FW_BOLD.0 as i32).unwrap_or((label_font, false));
        Some(Self {
            mem_dc,
            label_font,
            label_font_owned,
            monogram_font,
            monogram_font_owned,
            cache: HashMap::new(),
        })
    }

    fn font_for(&self, bold: bool) -> HFONT {
        if bold {
            self.monogram_font
        } else {
            self.label_font
        }
    }

    fn measure_utf16(&self, utf16: &[u16], bold: bool) -> Option<(i32, i32)> {
        if utf16.is_empty() {
            return Some((0, LABEL_FONT_PX));
        }
        let font = self.font_for(bold);
        let old = unsafe { SelectObject(self.mem_dc, HGDIOBJ(font.0)) };
        let mut sz = SIZE::default();
        let ok = unsafe { GetTextExtentPoint32W(self.mem_dc, utf16, &mut sz) }.as_bool();
        unsafe {
            let _ = SelectObject(self.mem_dc, old);
        }
        if ok && sz.cx > 0 && sz.cy > 0 {
            Some((sz.cx, sz.cy))
        } else {
            None
        }
    }

    /// Truncates `text` cleanly on Unicode scalar boundaries with trailing `...` to fit `max_px`.
    fn truncate_to_width(&self, text: &str, max_px: i32, bold: bool) -> Option<(String, i32, i32)> {
        let max_px = max_px.max(12);
        let full_u16: Vec<u16> = text.encode_utf16().collect();
        let (full_w, full_h) = self.measure_utf16(&full_u16, bold)?;
        if full_w <= max_px {
            return Some((text.to_string(), full_w, full_h));
        }

        let chars: Vec<char> = text.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        let mut best: Option<(String, i32, i32)> = None;

        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push_str("...");
            let u16s: Vec<u16> = candidate.encode_utf16().collect();
            let Some((w, h)) = self.measure_utf16(&u16s, bold) else {
                break;
            };
            if w <= max_px {
                best = Some((candidate, w, h));
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }

        if let Some(found) = best {
            Some(found)
        } else {
            let fallback = "...".to_string();
            let u16s: Vec<u16> = fallback.encode_utf16().collect();
            let (w, h) = self.measure_utf16(&u16s, bold)?;
            Some((fallback, w.min(max_px), h))
        }
    }

    fn rasterize(&mut self, text: &str, max_px: i32, bold: bool) -> Option<TextMask> {
        if text.is_empty() || max_px <= 0 {
            return None;
        }
        let key = (text.to_string(), bold, max_px);
        if let Some(cached) = self.cache.get(&key) {
            return Some(cached.clone());
        }

        let (fitted, text_w, text_h) = self.truncate_to_width(text, max_px, bold)?;
        let w = (text_w + 2).clamp(1, max_px + 2);
        let h = (text_h + 2).clamp(1, 32);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib =
            unsafe { CreateDIBSection(self.mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .ok()?;
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(dib);
            }
            return None;
        }

        let pixel_count = (w as usize) * (h as usize);
        unsafe {
            std::ptr::write_bytes(bits as *mut u8, 0, pixel_count * 4);
        }

        let old_bmp = unsafe { SelectObject(self.mem_dc, dib) };
        let font = self.font_for(bold);
        let old_font = unsafe { SelectObject(self.mem_dc, HGDIOBJ(font.0)) };
        unsafe {
            let _ = SetBkMode(self.mem_dc, TRANSPARENT);
            let _ = SetTextColor(self.mem_dc, COLORREF(0x00FF_FFFF));
        }

        let mut utf16: Vec<u16> = fitted.encode_utf16().collect();
        let mut rect = RECT {
            left: 1,
            top: 0,
            right: w,
            bottom: h,
        };
        unsafe {
            let _ = DrawTextW(
                self.mem_dc,
                &mut utf16,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            let _ = GdiFlush();
        }

        let src = unsafe { std::slice::from_raw_parts(bits as *const u8, pixel_count * 4) };
        let mut alpha = Vec::with_capacity(pixel_count);
        for px in src.as_chunks::<4>().0 {
            // White text on black background: BGRA luminance yields clean 0..=255 coverage.
            let b = u32::from(px[0]);
            let g = u32::from(px[1]);
            let r = u32::from(px[2]);
            let cov = ((r * 77 + g * 150 + b * 29) >> 8).min(255) as u8;
            alpha.push(cov);
        }

        unsafe {
            let _ = SelectObject(self.mem_dc, old_font);
            let _ = SelectObject(self.mem_dc, old_bmp);
            let _ = DeleteObject(dib);
        }

        let mask = TextMask {
            width: w as usize,
            height: h as usize,
            alpha,
        };
        if self.cache.len() >= 96 {
            self.cache.clear();
        }
        self.cache.insert(key, mask.clone());
        Some(mask)
    }
}

impl Drop for TextRasterizer {
    fn drop(&mut self) {
        if self.monogram_font_owned && !self.monogram_font.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.monogram_font.0));
            }
        }
        if self.label_font_owned && !self.label_font.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.label_font.0));
            }
        }
        if !self.mem_dc.0.is_null() {
            unsafe {
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

fn create_ui_font(px_height: i32, weight: i32) -> Option<(HFONT, bool)> {
    const FACES: [&str; 3] = ["Yu Gothic UI", "Meiryo UI", "Segoe UI"];
    for face in FACES {
        let mut wide: Vec<u16> = face.encode_utf16().collect();
        wide.push(0);
        let font = unsafe {
            CreateFontW(
                -px_height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_TT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR(wide.as_ptr()),
            )
        };
        if !font.0.is_null() {
            return Some((font, true));
        }
    }
    let stock = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    if !stock.0.is_null() {
        Some((HFONT(stock.0), false))
    } else {
        None
    }
}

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

enum OverlayCommand {
    SyncCursors(Vec<VirtualCursor>),
    Shutdown,
}

/// Manages transparent click-through virtual cursor overlays on a dedicated Win32 UI thread (FR-003).
pub struct OverlayManager {
    tx: mpsc::Sender<OverlayCommand>,
    stats: Arc<Mutex<OverlayStatsInternal>>,
    overlay_hwnds: Arc<Mutex<HashSet<u64>>>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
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
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));
        let stats_clone = Arc::clone(&stats);
        let hwnds_clone = Arc::clone(&overlay_hwnds);
        let done_clone = Arc::clone(&worker_done);

        let handle = thread::Builder::new()
            .name("crunch-mouse-overlay".into())
            .spawn(move || {
                struct OverlayDoneGuard(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for OverlayDoneGuard {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        if let Ok(mut done) = lock.lock() {
                            *done = true;
                            cvar.notify_all();
                        }
                    }
                }
                let _done_guard = OverlayDoneGuard(done_clone);
                run_overlay_loop(rx, stats_clone, hwnds_clone);
            })
            .ok();

        Self {
            tx,
            stats,
            overlay_hwnds,
            worker_done,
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

impl OverlayHost for OverlayManager {
    fn sync_cursors(&self, cursors: Vec<VirtualCursor>) {
        OverlayManager::sync_cursors(self, cursors);
    }

    fn overlay_window_ids(&self) -> HashSet<u64> {
        OverlayManager::overlay_hwnds(self)
    }

    fn stats(&self) -> OverlayStats {
        OverlayManager::stats(self)
    }
}

impl Drop for OverlayManager {
    fn drop(&mut self) {
        let _ = self.tx.send(OverlayCommand::Shutdown);
        if let Some(h) = self.handle.take() {
            let (lock, cvar) = &*self.worker_done;
            let finished = lock
                .lock()
                .ok()
                .and_then(|g| {
                    cvar.wait_timeout_while(g, Duration::from_secs(2), |done| !*done)
                        .ok()
                })
                .is_some_and(|(g, _)| *g);
            if finished {
                let _ = h.join();
            }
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
    let mut text_rasterizer = TextRasterizer::new();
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

            if !should_show {
                if let Some(cw) = windows_map.get_mut(&cursor.cursor_id) {
                    if cw.shown && !cw.hwnd.0.is_null() {
                        let _ = unsafe { ShowWindow(cw.hwnd, SW_HIDE) };
                        cw.shown = false;
                    }
                }
                continue;
            }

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

            visible_count += 1;
            render_cursor_window(cw.hwnd, cursor, now_ms, &mut icon_cache, &mut text_rasterizer);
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
    text_rasterizer: &mut Option<TextRasterizer>,
) {
    let canvas = compose_cursor_canvas(cursor, now_ms, icon_cache, text_rasterizer);
    present_layered_dib(
        hwnd,
        PointI32::new(cursor.position.x - HOTSPOT_X, cursor.position.y - HOTSPOT_Y),
        &canvas,
    );
}

fn compose_cursor_canvas(
    cursor: &VirtualCursor,
    now_ms: u64,
    icon_cache: &mut IconCache,
    text_rasterizer: &mut Option<TextRasterizer>,
) -> PixelCanvas {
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

    // 4. Character badge + status + Unicode name/activity pill + optional task progress bar.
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

    let badge_x = HOTSPOT_X + 16;
    let badge_y = HOTSPOT_Y + 10;
    let pill_x = badge_x + BADGE_SIZE as i32 + 4;
    let pill_y = badge_y + 1;
    let max_pill_w = (SURFACE_W - pill_x - 4).max(64);
    let max_text_w = (max_pill_w - 22).max(24);
    let has_progress = cursor.task_progress.is_some();

    let label_mask = text_rasterizer
        .as_mut()
        .and_then(|r| r.rasterize(&label, max_text_w, false));

    let (pill_w, pill_h) = if let Some(ref mask) = label_mask {
        let w = (mask.width as i32 + 22).clamp(56, max_pill_w);
        let h = if has_progress { 27 } else { 22 };
        (w, h)
    } else {
        let truncated_ascii: String = label.chars().take(32).collect();
        let text_w = (truncated_ascii.chars().count() as i32) * 6;
        let w = (text_w + 22).clamp(56, max_pill_w);
        let h = if has_progress { 24 } else { 19 };
        (w, h)
    };

    // Draw pill background & border.
    canvas.fill_rect(
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        CursorColor::rgba(20, 24, 34, 224),
    );
    canvas.stroke_rect(pill_x, pill_y, pill_w, pill_h, cursor.color);

    let text_area_h = if has_progress { pill_h - 6 } else { pill_h };
    canvas.fill_circle(pill_x + 8, pill_y + text_area_h / 2, 4, status_color);

    let text_color = CursorColor::rgba(245, 248, 255, 255);
    if let Some(ref mask) = label_mask {
        let ty = pill_y + ((text_area_h - mask.height as i32) / 2).max(1);
        canvas.blit_text_mask_with_shadow(pill_x + 15, ty, mask, text_color);
    } else {
        let truncated_ascii: String = label.chars().take(32).collect();
        canvas.draw_ascii_text(pill_x + 16, pill_y + 5, &truncated_ascii, text_color);
    }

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

    // Draw 24x24 circular character PNG badge, or graceful Unicode monogram fallback.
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
        let first_ch = display_name.chars().next().unwrap_or('A');
        let initial = if first_ch.is_ascii() {
            first_ch.to_ascii_uppercase().to_string()
        } else {
            first_ch.to_string()
        };
        let mono_mask = text_rasterizer
            .as_mut()
            .and_then(|r| r.rasterize(&initial, BADGE_SIZE as i32 - 4, true));
        if let Some(ref mask) = mono_mask {
            let mx = badge_cx - (mask.width as i32) / 2;
            let my = badge_cy - (mask.height as i32) / 2;
            canvas.blit_text_mask_with_shadow(mx, my, mask, CursorColor::rgba(255, 255, 255, 255));
        } else {
            canvas.draw_ascii_text(
                badge_cx - 2,
                badge_cy - 3,
                &initial,
                CursorColor::rgba(255, 255, 255, 255),
            );
        }
    }

    canvas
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

    /// Blends a GDI-rasterized Unicode coverage mask onto premultiplied BGRA with a subtle drop shadow.
    fn blit_text_mask_with_shadow(&mut self, ox: i32, oy: i32, mask: &TextMask, c: CursorColor) {
        self.blit_text_mask(ox, oy + 1, mask, CursorColor::rgba(0, 0, 0, 150));
        self.blit_text_mask(ox, oy, mask, c);
    }

    fn blit_text_mask(&mut self, ox: i32, oy: i32, mask: &TextMask, c: CursorColor) {
        for y in 0..mask.height {
            for x in 0..mask.width {
                let cov = mask.alpha[y * mask.width + x];
                if cov == 0 {
                    continue;
                }
                let eff_a = ((u32::from(c.a) * u32::from(cov)) / 255) as u8;
                if eff_a == 0 {
                    continue;
                }
                self.blend_pixel(
                    ox + x as i32,
                    oy + y as i32,
                    CursorColor::rgba(c.r, c.g, c.b, eff_a),
                );
            }
        }
    }

    /// Minimal built-in 5x7 ASCII bitmap font fallback (used only if GDI font creation fails).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_japanese_label_renders_non_transparent_distinct_glyphs() {
        let mut rasterizer = TextRasterizer::new().expect("GDI TextRasterizer must initialize");

        let jp_mask = rasterizer
            .rasterize("蒼井さくら · 確認中", 280, false)
            .expect("Japanese label must rasterize");
        let q_mask = rasterizer
            .rasterize("??????????", 280, false)
            .expect("fallback '?' label must rasterize");

        assert!(jp_mask.width > 40 && jp_mask.height >= 10);
        let jp_lit = jp_mask.alpha.iter().filter(|&&a| a >= 128).count();
        assert!(
            jp_lit >= 80,
            "expected at least 80 bright coverage pixels for Japanese text, got {jp_lit}"
        );
        assert_ne!(
            jp_mask.alpha, q_mask.alpha,
            "Japanese glyphs must not collapse to '?' fallback"
        );

        // Verify Japanese single-char monogram '蒼' is distinct from '?' too.
        let mono_jp = rasterizer.rasterize("蒼", 20, true).expect("kanji monogram");
        let mono_q = rasterizer.rasterize("?", 20, true).expect("'?' monogram");
        assert!(mono_jp.alpha.iter().filter(|&&a| a >= 128).count() >= 15);
        assert_ne!(mono_jp.alpha, mono_q.alpha);

        // Compose full layered cursor canvas and verify premultiplied BGRA alpha is preserved!
        let mut cursor = VirtualCursor::new(
            "agent-jp",
            "cur-jp",
            CursorColor::from_hex("#40C4FF").unwrap(),
        );
        cursor.character_name = Some("蒼井さくら".into());
        cursor.activity_label = "GitHub リポジトリを確認中...".into();
        cursor.task_progress = Some(60);

        let mut icon_cache = IconCache::new();
        let mut opt_rast = Some(rasterizer);
        let canvas = compose_cursor_canvas(&cursor, 0, &mut icon_cache, &mut opt_rast);

        let badge_x = HOTSPOT_X + 16;
        let badge_y = HOTSPOT_Y + 10;
        let pill_x = badge_x + BADGE_SIZE as i32 + 4;
        let pill_y = badge_y + 1;

        let mut opaque_white_text_pixels = 0usize;
        for y in (pill_y + 2)..(pill_y + 20) {
            for x in (pill_x + 15)..(SURFACE_W - 6) {
                let idx = (y as usize * canvas.width + x as usize) * 4;
                let (b, g, r, a) = (
                    canvas.bgra_premul[idx],
                    canvas.bgra_premul[idx + 1],
                    canvas.bgra_premul[idx + 2],
                    canvas.bgra_premul[idx + 3],
                );
                // Every pixel inside the pill MUST have intact alpha (never zeroed by GDI!)
                if a >= 220 && r >= 170 && g >= 170 && b >= 170 {
                    opaque_white_text_pixels += 1;
                }
            }
        }
        assert!(
            opaque_white_text_pixels >= 60,
            "expected >= 60 bright opaque white text pixels inside pill, got {opaque_white_text_pixels}"
        );

        // Verify badge monogram area also has bright opaque pixels for '夜'.
        let mut badge_white_pixels = 0usize;
        for y in (badge_y + 3)..(badge_y + BADGE_SIZE as i32 - 3) {
            for x in (badge_x + 3)..(badge_x + BADGE_SIZE as i32 - 3) {
                let idx = (y as usize * canvas.width + x as usize) * 4;
                let (b, g, r, a) = (
                    canvas.bgra_premul[idx],
                    canvas.bgra_premul[idx + 1],
                    canvas.bgra_premul[idx + 2],
                    canvas.bgra_premul[idx + 3],
                );
                if a >= 220 && r >= 180 && g >= 180 && b >= 180 {
                    badge_white_pixels += 1;
                }
            }
        }
        assert!(
            badge_white_pixels >= 10,
            "expected >= 10 bright opaque pixels for Japanese monogram '蒼', got {badge_white_pixels}"
        );
    }

    #[test]
    fn unicode_truncation_respects_utf8_boundaries_and_max_width() {
        let rasterizer = TextRasterizer::new().expect("GDI TextRasterizer must initialize");
        let long_jp = "蒼井さくら: これは非常に長い日本語の作業ラベルでキャンバス幅を超えるケースの検証です";
        let max_px = 160;
        let (fitted, w, h) = rasterizer
            .truncate_to_width(long_jp, max_px, false)
            .expect("truncation must succeed");
        assert!(fitted.ends_with("..."), "expected trailing '...', got '{fitted}'");
        assert!(fitted.starts_with("蒼井さくら"), "must preserve leading Japanese text");
        assert!(w <= max_px, "truncated width {w} must be <= {max_px}");
        assert!(h > 0);
    }
}
