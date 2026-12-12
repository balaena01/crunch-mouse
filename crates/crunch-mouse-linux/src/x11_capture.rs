use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_runtime::{
    client_bounds, invalid_crop, CaptureOptions, FrameCache, FrameRequest, RgbaImage,
};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as CompositeExt, Redirect};
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat as XImageFormat, Window};

use crate::x11_window::X11Client;

/// X11 screen/window capturer supporting `XComposite` backing-store redirect (for occluded
/// windows) + `GetImage` RGBA8 conversion and per-window clean-frame caching for diffs.
#[derive(Default)]
pub struct X11CaptureCache {
    last_frames: FrameCache,
}

impl X11CaptureCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&self, window_id: WindowId) {
        self.last_frames.invalidate(window_id);
    }

    pub fn active_count(&self) -> usize {
        self.last_frames.active_count()
    }

    pub fn capture_target(
        &self,
        client: &X11Client,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.capture_for_delivery(client, window, target, options, &FrameRequest::full(target))
    }

    pub fn capture_for_delivery(
        &self,
        client: &X11Client,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &FrameRequest,
    ) -> CaptureResult {
        match target {
            CaptureTarget::Window | CaptureTarget::Client => {
                let Some(win) = window else {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: "window capture requires window_id".into(),
                    });
                };
                self.capture_window_for_delivery(client, win, options, request)
            }
            CaptureTarget::SubRect { rect } => {
                let Some(win) = window else {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: "sub_rect capture requires window_id".into(),
                    });
                };
                let mut opts = options.clone();
                opts.crop_rect = Some(*rect);
                self.capture_window_for_delivery(client, win, &opts, request)
            }
            CaptureTarget::Desktop => {
                let screen = &client.conn.setup().roots[client.screen_num];
                let w = u32::from(screen.width_in_pixels);
                let h = u32::from(screen.height_in_pixels);
                let rect = RectI32::new(0, 0, w as i32, h as i32);
                match grab_drawable_rgba(client, client.root, 0, 0, w, h) {
                    Ok(img) => self.last_frames.render(
                        request,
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
                    Ok(img) => self.last_frames.render(
                        request,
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
            CaptureTarget::UiElement { element_id } => {
                let Some(win) = window else {
                    return invalid_crop();
                };
                let Ok(rect) = crate::atspi::AtSpi2Backend::element_bounds(win, element_id) else {
                    return invalid_crop();
                };
                let mut opts = options.clone();
                opts.crop_rect = Some(RectI32::new(
                    rect.left - win.client_rect.left,
                    rect.top - win.client_rect.top,
                    rect.right - win.client_rect.left,
                    rect.bottom - win.client_rect.top,
                ));
                let result = self.capture_window_for_delivery(client, win, &opts, request);
                if crate::atspi::AtSpi2Backend::element_bounds(win, element_id).ok() != Some(rect) {
                    self.invalidate(win.window_id);
                    return invalid_crop();
                }
                result
            }
        }
    }

    pub fn capture_window(
        &self,
        client: &X11Client,
        win: &WindowInfo,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.capture_window_for_delivery(
            client,
            win,
            options,
            &FrameRequest::full(&CaptureTarget::Window),
        )
    }

    pub fn capture_window_for_delivery(
        &self,
        client: &X11Client,
        win: &WindowInfo,
        options: &CaptureOptions,
        request: &FrameRequest,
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

        let capture_rect = match options.crop_rect {
            Some(crop) => match client_bounds(win, crop) {
                Some(rect) => rect,
                None => return invalid_crop(),
            },
            None => win.window_rect,
        };
        let (img, method) = match capture_region(client, xwin, options.crop_rect) {
            Ok(pair) => pair,
            Err(reason) => return CaptureResult::failed(CaptureStatus::Unavailable { reason }),
        };
        self.last_frames.render(
            request,
            img,
            method,
            win.window_id,
            win.window_rect,
            win.client_rect,
            capture_rect,
            win.dpi,
            options,
        )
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
        if let Some(rect) = client_roi {
            client_bounds(win, rect)?;
        }
        let (img, _) = capture_region(client, xwin, client_roi).ok()?;
        Some((img.width, img.height, img.data))
    }
}

/// Captures a window via `XComposite` offscreen redirect (if available) + `GetImage`,
/// falling back cleanly to direct `GetImage` on the window drawable.
pub fn capture_window_rgba(client: &X11Client, win: Window) -> Result<(RgbaImage, String), String> {
    capture_region(client, win, None)
}

fn capture_region(
    client: &X11Client,
    win: Window,
    roi: Option<RectI32>,
) -> Result<(RgbaImage, String), String> {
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
    let surface = RectI32::new(0, 0, w as i32, h as i32);
    let rect = roi.unwrap_or(surface);
    if surface.intersect(&rect) != Some(rect) {
        return Err("Invalid region / 取得範囲が無効です".into());
    }
    let img = grab_drawable_rgba(
        client,
        win,
        rect.left,
        rect.top,
        rect.width() as u32,
        rect.height() as u32,
    )?;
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
    composite::redirect_window(&client.conn, win, Redirect::AUTOMATIC)
        .ok()
        .is_some_and(|cookie| cookie.check().is_ok())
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
    let x_i16 = i16::try_from(x).map_err(|_| "Invalid X / X座標が無効です")?;
    let y_i16 = i16::try_from(y).map_err(|_| "Invalid Y / Y座標が無効です")?;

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
