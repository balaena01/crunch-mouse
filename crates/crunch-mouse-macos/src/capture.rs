#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_runtime::{
    crop_rgba, finalize_capture, finalize_capture_with_prev, CaptureOptions, RgbaImage,
};

use crate::ffi::CGPreflightScreenCaptureAccess;
use crate::model::{build_screencapture_args, decode_png_to_rgba};
use crate::window::list_monitors;

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// macOS 12–15+ window/screen capturer backed by Apple's `screencapture` (which uses
/// ScreenCaptureKit internally and works on macOS 15 Sequoia where `CGWindowListCreateImage`
/// was removed) with per-window clean-frame caching for pixel diffs.
#[derive(Default)]
pub struct MacosCaptureCache {
    last_frames: Mutex<HashMap<WindowId, RgbaImage>>,
}

impl MacosCaptureCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&self, window_id: WindowId) {
        if let Ok(mut g) = self.last_frames.lock() {
            g.remove(&window_id);
        }
    }

    pub fn active_count(&self) -> usize {
        self.last_frames.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn capture_target(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        if unsafe { CGPreflightScreenCaptureAccess() == 0 } {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "macOS Screen Recording permission is not granted (CGPreflightScreenCaptureAccess=false). Enable access in System Settings -> Privacy & Security -> Screen & System Audio Recording.".into(),
            });
        }

        if window.is_some_and(|w| w.minimized) {
            return CaptureResult::failed(CaptureStatus::Minimized);
        }

        let mon = match target {
            CaptureTarget::Monitor { monitor_id } => {
                let monitors = list_monitors();
                match monitor_id {
                    Some(id) => monitors.into_iter().find(|m| m.id == *id),
                    None => monitors.into_iter().find(|m| m.is_primary),
                }
            }
            _ => None,
        };

        let mut eff_opts = options.clone();
        if let CaptureTarget::SubRect { rect } = target {
            eff_opts.crop_rect = Some(*rect);
        }

        let mut img = match run_screencapture(window, target, mon.as_ref()) {
            Ok(i) => i,
            Err(reason) => return CaptureResult::failed(CaptureStatus::Unavailable { reason }),
        };

        match (window, target) {
            (
                Some(win),
                CaptureTarget::Window | CaptureTarget::Client | CaptureTarget::SubRect { .. },
            ) => {
                let capture_rect = if let Some(crop) = eff_opts.crop_rect {
                    let cx = crop.left.max(0) as u32;
                    let cy = crop.top.max(0) as u32;
                    let cw = crop.width().max(1) as u32;
                    let ch = crop.height().max(1) as u32;
                    if let Some(cropped) = crop_rgba(&img, cx, cy, cw, ch) {
                        img = cropped;
                        RectI32::new(
                            win.client_rect.left + cx as i32,
                            win.client_rect.top + cy as i32,
                            win.client_rect.left + cx as i32 + img.width as i32,
                            win.client_rect.top + cy as i32 + img.height as i32,
                        )
                    } else {
                        win.window_rect
                    }
                } else {
                    win.window_rect
                };

                let prev_clean = self
                    .last_frames
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&win.window_id).cloned());

                let (result, clean_img) = finalize_capture_with_prev(
                    img,
                    prev_clean.as_ref(),
                    "macos_screencapture_sck".into(),
                    win.window_id,
                    win.window_rect,
                    win.client_rect,
                    capture_rect,
                    win.dpi,
                    &eff_opts,
                );

                if let Ok(mut g) = self.last_frames.lock() {
                    if g.len() >= 16 && !g.contains_key(&win.window_id) {
                        g.clear();
                    }
                    g.insert(win.window_id, clean_img);
                }
                result
            }
            (_, CaptureTarget::Monitor { .. }) => {
                let rect = mon
                    .as_ref()
                    .map(|m| m.rect)
                    .unwrap_or_else(|| RectI32::new(0, 0, img.width as i32, img.height as i32));
                let dpi = mon.as_ref().map_or(96, |m| m.dpi_x);
                finalize_capture(
                    img,
                    "macos_screencapture_monitor".into(),
                    WindowId::new(0, 0, 0),
                    rect,
                    rect,
                    rect,
                    dpi,
                    &eff_opts,
                )
            }
            _ => {
                let rect = RectI32::new(0, 0, img.width as i32, img.height as i32);
                finalize_capture(
                    img,
                    "macos_screencapture_desktop".into(),
                    WindowId::new(0, 0, 0),
                    rect,
                    rect,
                    rect,
                    96,
                    &eff_opts,
                )
            }
        }
    }

    pub fn capture_raw_rgba(
        &self,
        win: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        if win.minimized || win.window_rect.is_empty() {
            return None;
        }
        if unsafe { CGPreflightScreenCaptureAccess() == 0 } {
            return None;
        }
        let img = run_screencapture(Some(win), &CaptureTarget::Window, None).ok()?;
        let final_img = if let Some(roi) = client_roi {
            let cx = roi.left.max(0) as u32;
            let cy = roi.top.max(0) as u32;
            let cw = roi.width().max(1) as u32;
            let ch = roi.height().max(1) as u32;
            crop_rgba(&img, cx, cy, cw, ch).unwrap_or(img)
        } else {
            img
        };
        Some((final_img.width, final_img.height, final_img.data))
    }
}

fn run_screencapture(
    window: Option<&WindowInfo>,
    target: &CaptureTarget,
    monitor: Option<&crunch_mouse_core::MonitorInfo>,
) -> Result<RgbaImage, String> {
    let base_dir = std::env::var_os("CRUNCH_SCRATCH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = base_dir.join(format!(
        "crunch-mouse-macos-cap-{}-{}.png",
        std::process::id(),
        seq
    ));
    let _guard = TempFileGuard(tmp_path.clone());
    let out_str = tmp_path.to_string_lossy().into_owned();

    let args = build_screencapture_args(window, target, monitor, &out_str)?;
    let status = Command::new("/usr/sbin/screencapture")
        .args(&args)
        .status()
        .map_err(|e| format!("failed to execute /usr/sbin/screencapture: {e}"))?;
    if !status.success() {
        return Err(format!(
            "/usr/sbin/screencapture exited with status {status}"
        ));
    }

    let png_bytes = fs::read(&tmp_path)
        .map_err(|e| format!("failed to read screencapture output '{}': {e}", tmp_path.display()))?;
    decode_png_to_rgba(&png_bytes)
}
