use crunch_mouse_core::{
    compute_image_diff, draw_diff_overlay_rgba, CaptureResult, CaptureStatus, EngineState,
    ImageDiffResult, ImageFormat, RectI32, SizeU32, SnapshotMeta, WindowId,
};

/// Platform-independent capture & VLM optimization options (FR-009 / Phase 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOptions {
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// Encoded image format for VLM optimization (`Png` default or `Jpeg`).
    pub format: ImageFormat,
    /// JPEG quality (`10..=100`, default `80`). Ignored when `format` is `Png`.
    pub quality: u8,
    /// Optional client-relative crop rectangle applied before downscaling.
    pub crop_rect: Option<RectI32>,
    /// When true, highlights changed pixel regions against the previous capture of the same window.
    pub include_diff_overlay: bool,
    /// When true, overlays a translucent client-coordinate grid and numeric labels on the captured image.
    pub grid: bool,
    /// Spacing in client pixels for the coordinate grid (`25..=500`, default `100`).
    pub grid_step: u32,
    /// If true, forces software/fallback window capture where applicable (e.g. PrintWindow on Windows).
    pub force_print_window: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_width: None,
            max_height: None,
            format: ImageFormat::Png,
            quality: 80,
            crop_rect: None,
            include_diff_overlay: false,
            grid: false,
            grid_step: 100,
            force_print_window: false,
        }
    }
}

/// Tightly packed RGBA8 image buffer (`width * height * 4` bytes).
#[derive(Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbaImage {
    pub fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= i32::MAX as u32
            && self.height <= i32::MAX as u32
            && self
                .width
                .checked_mul(self.height)
                .and_then(|n| n.checked_mul(4))
                .map(|n| n as usize)
                == Some(self.data.len())
    }
}

/// Crops an RGBA8 image to `(x, y, w, h)` clamped to image bounds.
pub fn crop_rgba(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Option<RgbaImage> {
    if !img.valid() || x >= img.width || y >= img.height {
        return None;
    }
    let cw = w.min(img.width - x);
    let ch = h.min(img.height - y);
    if cw == 0 || ch == 0 {
        return None;
    }
    let mut out = vec![0u8; (cw * ch * 4) as usize];
    for row in 0..ch as usize {
        let src_off = ((y as usize + row) * img.width as usize + x as usize) * 4;
        let dst_off = row * cw as usize * 4;
        out[dst_off..dst_off + cw as usize * 4]
            .copy_from_slice(&img.data[src_off..src_off + cw as usize * 4]);
    }
    Some(RgbaImage {
        width: cw,
        height: ch,
        data: out,
    })
}

/// Translate a client-relative ROI without ever widening an invalid crop to a full window.
pub fn client_bounds(window: &crunch_mouse_core::WindowInfo, crop: RectI32) -> Option<RectI32> {
    let client = window.client_rect;
    if crop.left < 0
        || crop.top < 0
        || crop.right <= crop.left
        || crop.bottom <= crop.top
        || crop.right > client.width()
        || crop.bottom > client.height()
    {
        return None;
    }
    let rect = RectI32::new(
        client.left.checked_add(crop.left)?,
        client.top.checked_add(crop.top)?,
        client.left.checked_add(crop.right)?,
        client.top.checked_add(crop.bottom)?,
    );
    (window.window_rect.intersect(&rect) == Some(rect)).then_some(rect)
}

/// Use the actual raster-to-window ratio. Window bounds may be in points (Retina).
pub fn crop_to_bounds(img: RgbaImage, surface: RectI32, rect: RectI32) -> Option<RgbaImage> {
    if !img.valid() || surface.is_empty() || surface.intersect(&rect) != Some(rect) {
        return None;
    }
    if surface == rect {
        return Some(img);
    }
    crop_region(&img, surface, rect)
}

/// Share a complete frame with the capture worker. Copy only requested subregions.
pub fn crop_shared(
    img: std::sync::Arc<RgbaImage>,
    surface: RectI32,
    rect: RectI32,
) -> Option<std::sync::Arc<RgbaImage>> {
    if !img.valid() || surface.is_empty() || surface.intersect(&rect) != Some(rect) {
        return None;
    }
    if surface == rect {
        return Some(img);
    }
    crop_region(&img, surface, rect).map(std::sync::Arc::new)
}

fn crop_region(img: &RgbaImage, surface: RectI32, rect: RectI32) -> Option<RgbaImage> {
    let scaled = |offset: i32, span: i32, pixels: u32, round_up: bool| {
        let n = offset as u64 * u64::from(pixels);
        let span = span as u64;
        (if round_up { n.div_ceil(span) } else { n / span }) as u32
    };
    let left = scaled(
        rect.left.checked_sub(surface.left)?,
        surface.width(),
        img.width,
        false,
    );
    let right = scaled(
        rect.right.checked_sub(surface.left)?,
        surface.width(),
        img.width,
        true,
    );
    let top = scaled(
        rect.top.checked_sub(surface.top)?,
        surface.height(),
        img.height,
        false,
    );
    let bottom = scaled(
        rect.bottom.checked_sub(surface.top)?,
        surface.height(),
        img.height,
        true,
    );
    crop_rgba(img, left, top, right - left, bottom - top)
}

pub fn invalid_crop() -> CaptureResult {
    CaptureResult::failed(CaptureStatus::Unavailable {
        reason: "Crop outside the selected surface. No image returned. / 指定範囲が対象外のため画像を返しませんでした。".into(),
    })
}

/// Aspect-preserving nearest-neighbor downscale when `img` exceeds `max_w` or `max_h`.
pub fn maybe_downscale(img: RgbaImage, max_w: Option<u32>, max_h: Option<u32>) -> RgbaImage {
    downscaled(&img, max_w, max_h).unwrap_or(img)
}

pub(crate) fn downscaled(
    img: &RgbaImage,
    max_w: Option<u32>,
    max_h: Option<u32>,
) -> Option<RgbaImage> {
    let mut scale = 1.0f64;
    if let Some(mw) = max_w {
        if mw > 0 && img.width > mw {
            scale = scale.min(f64::from(mw) / f64::from(img.width));
        }
    }
    if let Some(mh) = max_h {
        if mh > 0 && img.height > mh {
            scale = scale.min(f64::from(mh) / f64::from(img.height));
        }
    }
    if scale >= 1.0 || !img.valid() {
        return None;
    }
    let dst_w = ((f64::from(img.width) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(img.height) * scale).round() as u32).max(1);
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];
    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * u64::from(img.height)) / u64::from(dst_h)) as usize;
        for dx in 0..dst_w {
            let sx = ((u64::from(dx) * u64::from(img.width)) / u64::from(dst_w)) as usize;
            let si = (sy * img.width as usize + sx) * 4;
            let di = (dy as usize * dst_w as usize + dx as usize) * 4;
            out[di..di + 4].copy_from_slice(&img.data[si..si + 4]);
        }
    }
    Some(RgbaImage {
        width: dst_w,
        height: dst_h,
        data: out,
    })
}

/// Decodes PNG bytes (e.g. produced by `screencapture`) into a tightly packed RGBA8 `RgbaImage`.
pub fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<RgbaImage, String> {
    let mut decoder = png::Decoder::new(png_bytes);
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png read_info failed: {e}"))?;
    let info = reader.info();
    if u64::from(info.width) * u64::from(info.height) > 32 * 1024 * 1024 {
        return Err("Frame too large / 画像が大きすぎます".into());
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png next_frame failed: {e}"))?;
    if info.color_type == png::ColorType::Rgba {
        buf.truncate(info.buffer_size());
        return Ok(RgbaImage {
            width: info.width,
            height: info.height,
            data: buf,
        });
    }
    let raw = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize).saturating_mul(info.height as usize);
    let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
    match info.color_type {
        png::ColorType::Rgb => {
            if raw.len() < pixel_count * 3 {
                return Err("decoded RGB buffer shorter than expected".into());
            }
            for i in 0..pixel_count {
                rgba[i * 4] = raw[i * 3];
                rgba[i * 4 + 1] = raw[i * 3 + 1];
                rgba[i * 4 + 2] = raw[i * 3 + 2];
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            if raw.len() < pixel_count * 2 {
                return Err("decoded GrayscaleAlpha buffer shorter than expected".into());
            }
            for i in 0..pixel_count {
                let g = raw[i * 2];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = raw[i * 2 + 1];
            }
        }
        png::ColorType::Grayscale => {
            if raw.len() < pixel_count {
                return Err("decoded Grayscale buffer shorter than expected".into());
            }
            for i in 0..pixel_count {
                let g = raw[i];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = 255;
            }
        }
        other => {
            return Err(format!("unsupported PNG color type: {other:?}"));
        }
    }
    Ok(RgbaImage {
        width: info.width,
        height: info.height,
        data: rgba,
    })
}

pub fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, img.width, img.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png write_header: {e}"))?;
        writer
            .write_image_data(&img.data)
            .map_err(|e| format!("png write_image_data: {e}"))?;
    }
    Ok(buf)
}

pub fn encode_jpeg(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    if !img.valid() || img.width > u32::from(u16::MAX) || img.height > u32::from(u16::MAX) {
        return Err("Invalid JPEG dimensions / JPEGの画像サイズが無効です".into());
    }
    let mut buf = Vec::new();
    let encoder = jpeg_encoder::Encoder::new(&mut buf, quality.clamp(10, 100));
    encoder
        .encode(
            &img.data,
            img.width as u16,
            img.height as u16,
            jpeg_encoder::ColorType::Rgba,
        )
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(buf)
}

/// Legacy sampled digest. Never infer equality or authorize an action from it.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let step = if bytes.len() > 262_144 { 4 } else { 1 };
    let mut i = 0;
    while i < bytes.len() {
        hash ^= u64::from(bytes[i]);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    hash
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_capture(
    img: RgbaImage,
    method: String,
    window_id: WindowId,
    window_rect: RectI32,
    client_rect: RectI32,
    capture_rect: RectI32,
    dpi: u32,
    options: &CaptureOptions,
) -> CaptureResult {
    let (res, _) = finalize_capture_with_prev(
        img,
        None,
        method,
        window_id,
        window_rect,
        client_rect,
        capture_rect,
        dpi,
        options,
    );
    res
}

/// Runs VLM downscale, optional pixel-diff & overlay annotations, and PNG/JPEG encoding.
/// Returns `(CaptureResult, clean_unannotated_image)` so callers can cache the clean frame.
#[allow(clippy::too_many_arguments)]
pub fn finalize_capture_with_prev(
    mut img: RgbaImage,
    prev_clean: Option<&RgbaImage>,
    method: String,
    window_id: WindowId,
    window_rect: RectI32,
    client_rect: RectI32,
    capture_rect: RectI32,
    dpi: u32,
    options: &CaptureOptions,
) -> (CaptureResult, RgbaImage) {
    img = maybe_downscale(img, options.max_width, options.max_height);
    let digest = fnv1a_64(&img.data);

    let diff: Option<ImageDiffResult> = prev_clean.and_then(|prev| {
        if prev.width == img.width && prev.height == img.height {
            compute_image_diff(&prev.data, &img.data, img.width, img.height)
        } else {
            None
        }
    });

    let encoded = encode_annotated(&img, diff.as_ref(), client_rect, capture_rect, options);

    let result = match encoded {
        Ok(bytes) => {
            let meta = SnapshotMeta {
                snapshot_id: String::new(), // assigned by EngineState::register_snapshot
                window_id,
                window_rect,
                client_rect,
                capture_rect,
                image_size: SizeU32::new(img.width, img.height),
                dpi,
                generation: 0,
                captured_at_ms: EngineState::now_ms(),
            };
            CaptureResult {
                status: CaptureStatus::Captured { method },
                meta: Some(meta),
                png_bytes: bytes,
                mime_type: options.format.mime_type().to_string(),
                pixel_digest: Some(digest),
                diff,
            }
        }
        Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable {
            reason: format!("{:?} encode failed: {reason}", options.format),
        }),
    };
    (result, img)
}

pub(crate) fn encode_annotated(
    img: &RgbaImage,
    diff: Option<&ImageDiffResult>,
    client_rect: RectI32,
    capture_rect: RectI32,
    options: &CaptureOptions,
) -> Result<Vec<u8>, String> {
    let mut encode_target: Option<RgbaImage> = None;
    if options.include_diff_overlay {
        if let Some(d) = diff {
            if !d.changed_regions.is_empty() {
                let annotated = encode_target.get_or_insert_with(|| (*img).clone());
                draw_diff_overlay_rgba(
                    &mut annotated.data,
                    annotated.width,
                    annotated.height,
                    &d.changed_regions,
                );
            }
        }
    }
    if options.grid {
        let annotated = encode_target.get_or_insert_with(|| (*img).clone());
        let step = options.grid_step.clamp(25, 500);
        draw_coordinate_grid_rgba(
            &mut annotated.data,
            annotated.width,
            annotated.height,
            client_rect,
            capture_rect,
            step,
        );
    }

    let to_encode = encode_target.as_ref().unwrap_or(img);
    match options.format {
        ImageFormat::Png => encode_png(to_encode),
        ImageFormat::Jpeg => encode_jpeg(to_encode, options.quality),
    }
}

/// Draws a translucent client-coordinate grid (`grid_step` px spacing) and edge numeric labels
/// onto an RGBA8 buffer. Never modifies any OS window or screen.
pub fn draw_coordinate_grid_rgba(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    client_rect: RectI32,
    capture_rect: RectI32,
    grid_step: u32,
) {
    let w = width as i32;
    let h = height as i32;
    if w <= 0 || h <= 0 || rgba.len() < (w * h * 4) as usize {
        return;
    }
    let step = grid_step.clamp(25, 500) as i32;
    let cap_w = capture_rect.width().max(1) as f64;
    let cap_h = capture_rect.height().max(1) as f64;
    let scale_x = f64::from(w) / cap_w;
    let scale_y = f64::from(h) / cap_h;

    let origin_x = if client_rect.is_empty() {
        capture_rect.left
    } else {
        client_rect.left
    };
    let origin_y = if client_rect.is_empty() {
        capture_rect.top
    } else {
        client_rect.top
    };

    let min_cx = capture_rect.left - origin_x;
    let max_cx = capture_rect.right - origin_x;
    let min_cy = capture_rect.top - origin_y;
    let max_cy = capture_rect.bottom - origin_y;

    let first_x = ((min_cx as f64 / f64::from(step)).ceil() as i32) * step;
    let first_y = ((min_cy as f64 / f64::from(step)).ceil() as i32) * step;

    let mut xs = Vec::new();
    let mut cx = first_x;
    while cx < max_cx {
        let ix = (f64::from(cx - min_cx) * scale_x).round() as i32;
        if ix >= 0 && ix < w {
            xs.push((cx, ix));
        }
        cx += step;
    }

    let mut ys = Vec::new();
    let mut cy = first_y;
    while cy < max_cy {
        let iy = (f64::from(cy - min_cy) * scale_y).round() as i32;
        if iy >= 0 && iy < h {
            ys.push((cy, iy));
        }
        cy += step;
    }

    for &(_, ix) in &xs {
        for y in 0..h {
            blend_rgba(rgba, w, h, ix, y, 0, 220, 255, 115);
        }
    }
    for &(_, iy) in &ys {
        for x in 0..w {
            blend_rgba(rgba, w, h, x, iy, 255, 96, 120, 115);
        }
    }

    for &(_, ix) in &xs {
        for &(_, iy) in &ys {
            for d in -2..=2 {
                blend_rgba(rgba, w, h, ix + d, iy, 255, 240, 80, 185);
                if d != 0 {
                    blend_rgba(rgba, w, h, ix, iy + d, 255, 240, 80, 185);
                }
            }
        }
    }

    for &(cx_val, ix) in &xs {
        if cx_val > 0 {
            let tag = cx_val.to_string();
            let lx = (ix + 2).min(w - (tag.len() as i32 * 6 + 4)).max(2);
            draw_grid_label(rgba, w, h, lx, 3, &tag, 210);
            if h >= 600 {
                draw_grid_label(rgba, w, h, lx, h - 10, &tag, 190);
            }
        }
    }
    for &(cy_val, iy) in &ys {
        if cy_val > 0 {
            let tag = cy_val.to_string();
            let ly = (iy + 2).min(h - 11).max(14);
            draw_grid_label(rgba, w, h, 3, ly, &tag, 210);
            if w >= 800 {
                let rx = (w - (tag.len() as i32 * 6 + 3)).max(2);
                draw_grid_label(rgba, w, h, rx, ly, &tag, 190);
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_rgba(rgba: &mut [u8], w: i32, h: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if x < 0 || y < 0 || x >= w || y >= h || a == 0 {
        return;
    }
    let idx = ((y * w + x) * 4) as usize;
    let sa = u32::from(a);
    let inv = 255 - sa;
    rgba[idx] = ((u32::from(r) * sa + u32::from(rgba[idx]) * inv) / 255) as u8;
    rgba[idx + 1] = ((u32::from(g) * sa + u32::from(rgba[idx + 1]) * inv) / 255) as u8;
    rgba[idx + 2] = ((u32::from(b) * sa + u32::from(rgba[idx + 2]) * inv) / 255) as u8;
    rgba[idx + 3] = 255;
}

fn draw_grid_label(rgba: &mut [u8], w: i32, h: i32, ox: i32, oy: i32, text: &str, bg_alpha: u8) {
    let tw = (text.len() as i32) * 6;
    for py in (oy - 1)..(oy + 8) {
        for px in (ox - 1)..(ox + tw + 1) {
            blend_rgba(rgba, w, h, px, py, 10, 14, 22, bg_alpha);
        }
    }
    let mut x = ox;
    for ch in text.chars() {
        let bits = grid_digit_5x7(ch);
        for (row_idx, row) in bits.iter().enumerate() {
            for col in 0..5 {
                if (row >> (4 - col)) & 1 != 0 {
                    blend_rgba(rgba, w, h, x + col, oy + row_idx as i32, 248, 252, 255, 240);
                }
            }
        }
        x += 6;
    }
}

fn grid_digit_5x7(ch: char) -> [u8; 7] {
    match ch {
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
        ',' => [0x00, 0x00, 0x00, 0x00, 0x06, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_grid_draws_lines_and_labels_without_altering_clean_frame() {
        let (w, h) = (320u32, 240u32);
        let clean = RgbaImage {
            width: w,
            height: h,
            data: vec![30u8; (w * h * 4) as usize],
        };
        let rect = RectI32::new(100, 100, 420, 340);
        let opts = CaptureOptions {
            grid: true,
            grid_step: 100,
            ..Default::default()
        };
        let (res, returned_clean) = finalize_capture_with_prev(
            clean.clone(),
            None,
            "test".into(),
            WindowId::new(1, 1, 1),
            rect,
            rect,
            rect,
            96,
            &opts,
        );
        assert!(matches!(res.status, CaptureStatus::Captured { .. }));
        assert_eq!(returned_clean.data, clean.data);

        let decoder = png::Decoder::new(res.png_bytes.as_slice());
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        let pixels = &buf[..info.buffer_size()];
        let idx_v = ((50 * w + 100) * 4) as usize;
        assert!(pixels[idx_v + 1] > 90 && pixels[idx_v + 2] > 100);
        let idx_h = ((100 * w + 50) * 4) as usize;
        assert!(pixels[idx_h] > 100);

        let mut top_label_bright = 0usize;
        for y in 3..10u32 {
            for x in 102..120u32 {
                let i = ((y * w + x) * 4) as usize;
                if pixels[i] > 200 && pixels[i + 1] > 200 && pixels[i + 2] > 200 {
                    top_label_bright += 1;
                }
            }
        }
        assert!(top_label_bright >= 15, "top-edge X label should render");

        let mut left_label_bright = 0usize;
        for y in 102..109u32 {
            for x in 3..21u32 {
                let i = ((y * w + x) * 4) as usize;
                if pixels[i] > 200 && pixels[i + 1] > 200 && pixels[i + 2] > 200 {
                    left_label_bright += 1;
                }
            }
        }
        assert!(left_label_bright >= 15, "left-edge Y label should render");

        for y in 104..116u32 {
            for x in 104..148u32 {
                let i = ((y * w + x) * 4) as usize;
                assert_eq!(
                    (pixels[i], pixels[i + 1], pixels[i + 2]),
                    (30, 30, 30),
                    "interior pixel ({x},{y}) must not be covered by an intersection label"
                );
            }
        }
    }
}
