use std::collections::HashMap;
use std::sync::Mutex;

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_runtime::{
    crop_rgba, finalize_capture, finalize_capture_with_prev, CaptureOptions, RgbaImage,
};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as CompositeExt, Redirect};
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat as XImageFormat, Window};

use crate::x11_window::X11Client;

/// X11 screen/window capturer supporting `XComposite` backing-store redirect (for occluded
/// windows) + `GetImage` RGBA8 conversion and per-window clean-frame caching for diffs.
#[derive(Default)]
pub struct X11CaptureCache {
    last_frames: Mutex<HashMap<WindowId, RgbaImage>>,
}

impl X11CaptureCache {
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
        client: &X11Client,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        match target {
            CaptureTarget::Window | CaptureTarget::Client => {
                let Some(win) = window else {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: "window capture requires window_id".into(),
                    });
                };
                self.capture_window(client, win, options)
            }
            CaptureTarget::SubRect { rect } => {
                let Some(win) = window else {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: "sub_rect capture requires window_id".into(),
                    });
                };
                let mut opts = options.clone();
                opts.crop_rect = Some(*rect);
                self.capture_window(client, win, &opts)
            }
            CaptureTarget::Desktop => {
                let screen = &client.conn.setup().roots[client.screen_num];
                let w = u32::from(screen.width_in_pixels);
                let h = u32::from(screen.height_in_pixels);
                let rect = RectI32::new(0, 0, w as i32, h as i32);
                match grab_drawable_rgba(client, client.root, 0, 0, w, h) {
                    Ok(img) => finalize_capture(
                        img,
                        "x11_root_get_image".into(),
                        WindowId::new(0, 0, 0),
                        rect,
                        rect,
                        rect,
                        96,
                        options,
                    ),
                    Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable { reason }),
                }
            }
            CaptureTarget::Monitor { monitor_id } => {
                let monitors = client.list_monitors();
                let mon = match monitor_id {
                    Some(id) => monitors.into_iter().find(|m| m.id == *id),
                    None => monitors.into_iter().find(|m| m.is_primary),
                };
                let Some(mon) = mon else {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: "requested monitor not found".into(),
                    });
                };
                match grab_drawable_rgba(
                    client,
                    client.root,
                    mon.rect.left,
                    mon.rect.top,
                    mon.rect.width().max(1) as u32,
                    mon.rect.height().max(1) as u32,
                ) {
                    Ok(img) => finalize_capture(
                        img,
                        "x11_monitor_get_image".into(),
                        WindowId::new(0, 0, 0),
                        mon.rect,
                        mon.rect,
                        mon.rect,
                        mon.dpi_x,
                        options,
                    ),
                    Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable { reason }),
                }
            }
            CaptureTarget::UiElement { .. } => {
                CaptureResult::failed(CaptureStatus::Unavailable {
                    reason: "UiElement capture is not yet supported on X11; use Region or Window capture".into(),
                })
            }
        }
    }

    pub fn capture_window(
        &self,
        client: &X11Client,
        win: &WindowInfo,
        options: &CaptureOptions,
    ) -> CaptureResult {
        if win.minimized {
            return CaptureResult::failed(CaptureStatus::Minimized);
        }
        let Ok(xwin) = u32::try_from(win.native_id()) else {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "invalid X11 window handle".into(),
            });
        };
        if !client.is_window_alive(xwin) || win.window_rect.is_empty() {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "target X11 window is closed or has empty bounds".into(),
            });
        }

        let (mut img, method) = match capture_window_rgba(client, xwin) {
            Ok(pair) => pair,
            Err(reason) => return CaptureResult::failed(CaptureStatus::Unavailable { reason }),
        };

        let capture_rect = if let Some(crop) = options.crop_rect {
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
            method,
            win.window_id,
            win.window_rect,
            win.client_rect,
            capture_rect,
            win.dpi,
            options,
        );

        if let Ok(mut g) = self.last_frames.lock() {
            if g.len() >= 16 && !g.contains_key(&win.window_id) {
                g.clear();
            }
            g.insert(win.window_id, clean_img);
        }

        result
    }

    pub fn capture_raw_rgba(
        &self,
        client: &X11Client,
        win: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        if win.minimized || win.window_rect.is_empty() {
            return None;
        }
        let xwin = u32::try_from(win.native_id()).ok()?;
        let (img, _) = capture_window_rgba(client, xwin).ok()?;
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

/// Captures a window via `XComposite` offscreen redirect (if available) + `GetImage`,
/// falling back cleanly to direct `GetImage` on the window drawable.
pub fn capture_window_rgba(client: &X11Client, win: Window) -> Result<(RgbaImage, String), String> {
    let geom = client
        .conn
        .get_geometry(win)
        .map_err(|e| format!("get_geometry send: {e}"))?
        .reply()
        .map_err(|e| format!("get_geometry reply: {e}"))?;
    let w = u32::from(geom.width);
    let h = u32::from(geom.height);
    if w == 0 || h == 0 {
        return Err("target window has zero width/height".into());
    }

    // Attempt XComposite redirect so occluded windows still have an offscreen backing pixmap.
    let composite_active = try_enable_composite_redirect(client, win);
    let img = grab_drawable_rgba(client, win, 0, 0, w, h)?;
    let method = if composite_active {
        "x11_composite_get_image".into()
    } else {
        "x11_get_image".into()
    };
    Ok((img, method))
}

fn try_enable_composite_redirect(client: &X11Client, win: Window) -> bool {
    let version_ok = client
        .conn
        .composite_query_version(0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    if !version_ok {
        return false;
    }
    let _ = composite::redirect_window(&client.conn, win, Redirect::AUTOMATIC);
    let _ = client.conn.flush();
    true
}

pub fn grab_drawable_rgba(
    client: &X11Client,
    drawable: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RgbaImage, String> {
    let w_u16 = u16::try_from(width).map_err(|_| "capture width exceeds u16::MAX".to_string())?;
    let h_u16 = u16::try_from(height).map_err(|_| "capture height exceeds u16::MAX".to_string())?;
    let x_i16 = i16::try_from(x).unwrap_or(0);
    let y_i16 = i16::try_from(y).unwrap_or(0);

    let reply = client
        .conn
        .get_image(
            XImageFormat::Z_PIXMAP,
            drawable,
            x_i16,
            y_i16,
            w_u16,
            h_u16,
            !0,
        )
        .map_err(|e| format!("X11 GetImage send failed: {e}"))?
        .reply()
        .map_err(|e| format!("X11 GetImage reply failed: {e}"))?;

    let bpp = client
        .conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|f| f.depth == reply.depth)
        .map(|f| f.bits_per_pixel)
        .unwrap_or(32);

    let rgba = convert_x11_zpixmap_to_rgba(&reply.data, width, height, bpp)?;
    Ok(RgbaImage {
        width,
        height,
        data: rgba,
    })
}

/// Converts little-endian X11 ZPixmap data (24bpp or 32bpp BGRX/BGRA) into tightly packed RGBA8.
pub fn convert_x11_zpixmap_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    bits_per_pixel: u8,
) -> Result<Vec<u8>, String> {
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let mut out = vec![0u8; pixel_count.saturating_mul(4)];
    match bits_per_pixel {
        32 => {
            if raw.len() < pixel_count * 4 {
                return Err(format!(
                    "X11 32bpp image buffer too short: {} < {}",
                    raw.len(),
                    pixel_count * 4
                ));
            }
            for i in 0..pixel_count {
                let si = i * 4;
                out[si] = raw[si + 2]; // R
                out[si + 1] = raw[si + 1]; // G
                out[si + 2] = raw[si]; // B
                out[si + 3] = 255; // Opaque window pixel
            }
        }
        24 => {
            if raw.len() < pixel_count * 3 {
                return Err(format!(
                    "X11 24bpp image buffer too short: {} < {}",
                    raw.len(),
                    pixel_count * 3
                ));
            }
            for i in 0..pixel_count {
                let si = i * 3;
                let di = i * 4;
                out[di] = raw[si + 2];
                out[di + 1] = raw[si + 1];
                out[di + 2] = raw[si];
                out[di + 3] = 255;
            }
        }
        other => {
            return Err(format!("unsupported X11 bits_per_pixel: {other}"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_32bpp_bgrx_to_opaque_rgba() {
        // B=10, G=20, R=30, X=0
        let raw = vec![10, 20, 30, 0, 1, 2, 3, 99];
        let rgba = convert_x11_zpixmap_to_rgba(&raw, 2, 1, 32).unwrap();
        assert_eq!(rgba, vec![30, 20, 10, 255, 3, 2, 1, 255]);
    }

    #[test]
    fn converts_24bpp_bgr_to_opaque_rgba() {
        let raw = vec![10, 20, 30, 1, 2, 3];
        let rgba = convert_x11_zpixmap_to_rgba(&raw, 2, 1, 24).unwrap();
        assert_eq!(rgba, vec![30, 20, 10, 255, 3, 2, 1, 255]);
    }
}
