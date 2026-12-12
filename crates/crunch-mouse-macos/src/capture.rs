#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_runtime::{
    client_bounds, invalid_crop, CaptureOptions, FrameCache, FrameRequest, RgbaImage,
};

use crate::ffi::CGPreflightScreenCaptureAccess;
use crate::model::{build_screencapture_args, decode_png_to_rgba};
use crate::window::list_monitors;

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("frame.png"));
        let _ = fs::remove_dir(&self.0);
    }
}

/// One-shot capture by default. An optional SCStream only observes an acquired window.
#[derive(Default)]
pub struct MacosCaptureCache {
    last_frames: FrameCache,
    #[cfg(feature = "screen-capture-kit")]
    streams: std::sync::OnceLock<Option<crate::stream::StreamPool<crate::sck::NativeStream>>>,
}

impl MacosCaptureCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&self, window_id: WindowId) {
        #[cfg(feature = "screen-capture-kit")]
        if let Some(Some(pool)) = self.streams.get() {
            pool.invalidate(window_id);
        }
        self.last_frames.invalidate(window_id);
    }

    pub fn active_count(&self) -> usize {
        #[cfg(feature = "screen-capture-kit")]
        if Self::stream_selected() {
            return self
                .streams
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |pool| pool.active());
        }
        self.last_frames.active_count()
    }

    pub(crate) fn stream_selected() -> bool {
        cfg!(feature = "screen-capture-kit")
            && std::env::var_os("CRUNCH_MOUSE_MACOS_CAPTURE").as_deref()
                == Some(std::ffi::OsStr::new("sck"))
    }

    pub(crate) fn stop_streams(&self, _agent: Option<&str>) {
        #[cfg(feature = "screen-capture-kit")]
        if let Some(Some(pool)) = self.streams.get() {
            pool.stop(_agent);
        }
    }

    pub fn capture_target(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.capture_for_delivery(window, target, options, &FrameRequest::full(target))
    }

    pub fn capture_for_delivery(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &FrameRequest,
    ) -> CaptureResult {
        self.capture_checked(window, target, options, request, None)
    }

    pub(crate) fn capture_checked(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &FrameRequest,
        lease: Option<&dyn Fn() -> bool>,
    ) -> CaptureResult {
        if unsafe { CGPreflightScreenCaptureAccess() == 0 } {
            self.stop_streams(None);
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "macOS Screen Recording permission is not granted (CGPreflightScreenCaptureAccess=false). Enable access in System Settings -> Privacy & Security -> Screen & System Audio Recording.".into(),
            });
        }

        if window.is_some_and(|w| w.minimized) {
            if let Some(win) = window {
                self.invalidate(win.window_id);
            }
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

        let element_bounds = if let CaptureTarget::UiElement { element_id } = target {
            let Some(win) = window else {
                return invalid_crop();
            };
            let Ok(bounds) = crate::ax::MacAxBackend::element_bounds(win, element_id) else {
                return invalid_crop();
            };
            if bounds.is_empty() || win.window_rect.intersect(&bounds) != Some(bounds) {
                return invalid_crop();
            }
            Some(bounds)
        } else {
            None
        };
        let requested = match (window, element_bounds, eff_opts.crop_rect) {
            (_, Some(bounds), _) => Some(bounds),
            (Some(win), _, Some(roi)) => {
                let Some(rect) = client_bounds(win, roi) else {
                    return invalid_crop();
                };
                Some(rect)
            }
            (Some(win), _, _) if matches!(target, CaptureTarget::Client) => Some(win.client_rect),
            (Some(win), _, _) => Some(win.window_rect),
            _ => None,
        };
        let source = if element_bounds.is_some() {
            &CaptureTarget::Window
        } else {
            target
        };
        let (img, method) = match self.read_pixels(window, source, mon.as_ref(), &eff_opts, lease) {
            Ok(i) => i,
            Err(reason) => return CaptureResult::failed(CaptureStatus::Unavailable { reason }),
        };

        match (window, target) {
            (
                Some(win),
                CaptureTarget::Window
                | CaptureTarget::Client
                | CaptureTarget::SubRect { .. }
                | CaptureTarget::UiElement { .. },
            ) => {
                let Some(rect) = requested else {
                    return invalid_crop();
                };
                if let CaptureTarget::UiElement { element_id } = target {
                    if crate::ax::MacAxBackend::element_bounds(win, element_id).ok()
                        != element_bounds
                    {
                        return invalid_crop();
                    }
                }
                let Some(img) = crunch_mouse_runtime::crop_to_bounds(img, win.window_rect, rect)
                else {
                    return invalid_crop();
                };
                self.last_frames.render(
                    request,
                    img,
                    method.into(),
                    win.window_id,
                    win.window_rect,
                    win.client_rect,
                    rect,
                    win.dpi,
                    &eff_opts,
                )
            }
            (_, CaptureTarget::Monitor { .. }) => {
                let rect = mon
                    .as_ref()
                    .map(|m| m.rect)
                    .unwrap_or_else(|| RectI32::new(0, 0, img.width as i32, img.height as i32));
                let dpi = mon.as_ref().map_or(96, |m| m.dpi_x);
                self.last_frames.render(
                    request,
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
                self.last_frames.render(
                    request,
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

    fn read_pixels(
        &self,
        window: Option<&WindowInfo>,
        source: &CaptureTarget,
        monitor: Option<&crunch_mouse_core::MonitorInfo>,
        _options: &CaptureOptions,
        _lease: Option<&dyn Fn() -> bool>,
    ) -> Result<(RgbaImage, &'static str), String> {
        #[cfg(feature = "screen-capture-kit")]
        if let (Some(win), Some(lease)) = (window, _lease) {
            if Self::stream_selected()
                && !_options.force_print_window
                && matches!(
                    source,
                    CaptureTarget::Window | CaptureTarget::Client | CaptureTarget::SubRect { .. }
                )
            {
                let pool = self.streams.get_or_init(|| {
                    crate::stream::StreamPool::new(std::time::Duration::from_secs(2))
                });
                return crate::stream::read_window(
                    pool.as_ref(),
                    win,
                    lease,
                    || {
                        (unsafe { CGPreflightScreenCaptureAccess() != 0 })
                            && crate::window::resolve_window_id(win.window_id, &|_| None)
                                .is_some_and(|live| {
                                    live.visible
                                        && !live.minimized
                                        && live.app_name == win.app_name
                                        && live.title == win.title
                                        && live.window_rect == win.window_rect
                                        && live.client_rect == win.client_rect
                                        && live.dpi == win.dpi
                                })
                    },
                    crate::sck::NativeStream::create,
                    || run_screencapture(Some(win), &CaptureTarget::Window, None),
                );
            }
        }
        run_screencapture(window, source, monitor).map(|img| (img, "macos_screencapture"))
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
        let bounds = match client_roi {
            Some(roi) => Some(client_bounds(win, roi)?),
            None => None,
        };
        let img = run_screencapture(Some(win), &CaptureTarget::Window, None).ok()?;
        let final_img = if let Some(rect) = bounds {
            crunch_mouse_runtime::crop_to_bounds(img, win.window_rect, rect)?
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
    // Never reuse an existing directory or follow a stale output file.
    let directory = base_dir.join(format!(
        "crunch-mouse-macos-cap-{}-{}",
        std::process::id(),
        seq
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|_| {
            "Private capture directory unavailable / 専用の一時領域を確保できませんでした"
        })?;
    let _guard = TempFileGuard(directory.clone());
    let tmp_path = directory.join("frame.png");
    let out_str = tmp_path
        .to_str()
        .filter(|_| tmp_path.is_absolute())
        .ok_or("Invalid output path / 出力先の指定が無効です")?;

    let args = build_screencapture_args(window, target, monitor, out_str)?;
    let status = Command::new("/usr/sbin/screencapture")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to execute /usr/sbin/screencapture: {e}"))?;
    if !status.success() {
        return Err(format!(
            "/usr/sbin/screencapture exited with status {status}"
        ));
    }

    let valid = fs::symlink_metadata(&tmp_path)
        .is_ok_and(|m| m.is_file() && (1..=128 * 1024 * 1024).contains(&m.len()));
    if !valid {
        return Err("Invalid capture file / 取得した画像の形式またはサイズが無効です".into());
    }
    let png_bytes = fs::read(&tmp_path)
        .map_err(|_| "Cannot read capture / 取得した画像を読み込めませんでした")?;
    decode_png_to_rgba(&png_bytes)
}
