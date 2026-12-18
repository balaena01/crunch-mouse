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
    /// When true, overlays a translucent capture-image pixel-coordinate grid and numeric labels on the final image.
    pub grid: bool,
    /// Spacing in output image pixels for the coordinate grid (`25..=500`, default `100`).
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
                redaction: None,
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

/// Draws a translucent `capture_image` pixel-coordinate grid (`grid_step` px spacing),
/// half-step dotted minor guides, intersection labels, and edge numeric labels onto the
/// final (post-downscale) RGBA8 buffer. Never modifies any OS window or screen.
pub fn draw_coordinate_grid_rgba(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    _client_rect: RectI32,
    _capture_rect: RectI32,
    grid_step: u32,
) {
    let w = width as i32;
    let h = height as i32;
    if w <= 0 || h <= 0 || rgba.len() < (w * h * 4) as usize {
        return;
    }
    let step = grid_step.clamp(25, 500) as i32;

    let mut xs = Vec::new();
    let mut ix = step;
    while ix < w {
        xs.push(ix);
        ix += step;
    }

    let mut ys = Vec::new();
    let mut iy = step;
    while iy < h {
        ys.push(iy);
        iy += step;
    }

    // Subtle dotted half-step minor guides (e.g. 50px when grid_step is 100) when spacing allows.
    let half = step / 2;
    if half >= 12 && step >= 40 {
        let mut mx = half;
        while mx < w {
            for y in 0..h {
                if y % 6 < 2 {
                    blend_rgba(rgba, w, h, mx, y, 0, 210, 255, 55);
                }
            }
            mx += step;
        }
        let mut my = half;
        while my < h {
            for x in 0..w {
                if x % 6 < 2 {
                    blend_rgba(rgba, w, h, x, my, 255, 110, 130, 55);
                }
            }
            my += step;
        }
    }

    for &ix in &xs {
        for y in 0..h {
            blend_rgba(rgba, w, h, ix, y, 0, 220, 255, 120);
        }
    }
    for &iy in &ys {
        for x in 0..w {
            blend_rgba(rgba, w, h, x, iy, 255, 96, 120, 120);
        }
    }

    for &ix in &xs {
        for &iy in &ys {
            for d in -2..=2 {
                blend_rgba(rgba, w, h, ix + d, iy, 255, 240, 80, 195);
                if d != 0 {
                    blend_rgba(rgba, w, h, ix, iy + d, 255, 240, 80, 195);
                }
            }
        }
    }

    // Compact dark-backed "X,Y" labels at grid intersections in final capture_image pixel coordinates
    // so central coordinates are readable at a glance on both dark and light backgrounds.
    let stride_x = if step >= 68 {
        1
    } else if step >= 34 {
        2
    } else {
        3
    };
    let stride_y = if step >= 28 { 1 } else { 2 };
    let min_lx = 26;
    let min_ly = 14;
    let max_rx = if w >= 800 { w - 28 } else { w - 3 };
    let max_by = if h >= 600 { h - 14 } else { h - 3 };

    for (xi, &ix) in xs.iter().enumerate() {
        if xi % stride_x != 0 {
            continue;
        }
        for (yi, &iy) in ys.iter().enumerate() {
            if yi % stride_y != 0 {
                continue;
            }
            let tag = format!("{ix},{iy}");
            let tw = (tag.len() as i32) * 6;
            let lx = ix + 4;
            let ly = iy + 4;
            if lx >= min_lx && ly >= min_ly && lx + tw < max_rx && ly + 8 <= max_by {
                draw_grid_label(rgba, w, h, lx, ly, &tag, 180);
            }
        }
    }

    for &ix in &xs {
        let tag = ix.to_string();
        let lx = (ix + 2).min(w - (tag.len() as i32 * 6 + 4)).max(2);
        draw_grid_label(rgba, w, h, lx, 3, &tag, 215);
        if h >= 600 {
            draw_grid_label(rgba, w, h, lx, h - 10, &tag, 195);
        }
    }
    for &iy in &ys {
        let tag = iy.to_string();
        let ly = (iy + 2).min(h - 11).max(14);
        draw_grid_label(rgba, w, h, 3, ly, &tag, 215);
        if w >= 800 {
            let rx = (w - (tag.len() as i32 * 6 + 3)).max(2);
            draw_grid_label(rgba, w, h, rx, ly, &tag, 195);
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

        // Minor 50px dotted guide should draw on dash pixels (y % 6 < 2) and leave gaps untouched.
        let minor_dash = ((6 * w + 50) * 4) as usize;
        let minor_gap = ((9 * w + 50) * 4) as usize;
        assert!(
            pixels[minor_dash + 2] > 50,
            "minor 50px vertical dash should render"
        );
        assert_eq!(
            (pixels[minor_gap], pixels[minor_gap + 1], pixels[minor_gap + 2]),
            (30, 30, 30),
            "minor 50px vertical gap should stay untouched"
        );

        // Intersection label "100,100" should render at (104, 104) with bright digits on dark pill.
        let mut intersection_bright = 0usize;
        for y in 104..111u32 {
            for x in 104..146u32 {
                let i = ((y * w + x) * 4) as usize;
                if pixels[i] > 200 && pixels[i + 1] > 200 && pixels[i + 2] > 200 {
                    intersection_bright += 1;
                }
            }
        }
        assert!(
            intersection_bright >= 35,
            "intersection coordinate label '100,100' should render (got {intersection_bright} bright pixels)"
        );
    }

    #[test]
    fn coordinate_grid_intersection_labels_have_contrast_on_light_bg_and_handle_dense_steps() {
        let (w, h) = (320u32, 240u32);
        let mut light = vec![245u8; (w * h * 4) as usize];
        let rect = RectI32::new(0, 0, w as i32, h as i32);
        draw_coordinate_grid_rgba(&mut light, w, h, rect, rect, 100);

        // Dark background pill around (104, 104) should visibly darken the white background,
        // while foreground glyph pixels stay bright white.
        let mut darkened = 0usize;
        let mut bright = 0usize;
        for y in 103..112u32 {
            for x in 103..147u32 {
                let i = ((y * w + x) * 4) as usize;
                if light[i] < 120 && light[i + 1] < 120 && light[i + 2] < 120 {
                    darkened += 1;
                } else if light[i] > 220 && light[i + 1] > 220 && light[i + 2] > 220 {
                    bright += 1;
                }
            }
        }
        assert!(darkened >= 100, "label pill should darken white background");
        assert!(bright >= 35, "label digits should remain bright");

        // Dense grid_step (25px) should cull intersection labels cleanly without panic or overflow.
        let mut dense = vec![20u8; (w * h * 4) as usize];
        draw_coordinate_grid_rgba(&mut dense, w, h, rect, rect, 25);
        let idx = ((25 * w + 25) * 4) as usize;
        assert!(dense[idx] > 100 && dense[idx + 1] > 100);
    }

    #[test]
    fn downscaled_capture_draws_grid_in_final_capture_image_pixels() {
        // Aim Trainer Chrome case: 972x982 window downscaled with max_height=900 -> 891x900.
        let src_w = 972u32;
        let src_h = 982u32;
        let clean = RgbaImage {
            width: src_w,
            height: src_h,
            data: vec![30u8; (src_w * src_h * 4) as usize],
        };
        let capture_rect = RectI32::new(2581, 191, 3553, 1173); // 972x982
        let opts = CaptureOptions {
            max_height: Some(900),
            grid: true,
            grid_step: 100,
            ..Default::default()
        };
        let (res, returned_clean) = finalize_capture_with_prev(
            clean,
            None,
            "wgc_hw".into(),
            WindowId::new(1, 2, 3),
            RectI32::new(2574, 191, 3560, 1180),
            capture_rect,
            capture_rect,
            96,
            &opts,
        );
        let meta = res.meta.expect("snapshot meta");
        assert_eq!(meta.image_size, SizeU32::new(891, 900));
        assert_eq!(returned_clean.width, 891);
        assert_eq!(returned_clean.height, 900);
        // Clean frame must remain unannotated for pixel_digest / diff stability.
        assert!(returned_clean.data.iter().all(|&b| b == 30));

        let decoded = decode_png_to_rgba(&res.png_bytes).unwrap();
        assert_eq!((decoded.width, decoded.height), (891, 900));
        let px = |x: u32, y: u32| -> (u8, u8, u8) {
            let i = ((y * decoded.width + x) * 4) as usize;
            (decoded.data[i], decoded.data[i + 1], decoded.data[i + 2])
        };

        // Major vertical lines must sit at exact post-downscale pixel x = 100, 200, ..., 800
        // (and NOT at scaled pre-downscale positions like 600 * 891/972 = 550 or 900 * 891/972 = 825).
        for x in [100u32, 200, 600, 800] {
            let (_, g, b) = px(x, 33);
            assert!(g > 90 && b > 100, "major vertical line missing at x={x}");
        }
        // Old pre-downscale x=600 -> 550 (which is also a minor line at 550, check gap pixel y=33 where 33%6==3)
        // and x=900 -> 825 must NOT have a major vertical line!
        assert_eq!(
            px(825, 33),
            (30, 30, 30),
            "900px unscaled line must NOT appear at x=825 inside 891px-wide image"
        );
        assert_eq!(
            px(550, 33),
            (30, 30, 30),
            "600px unscaled line must NOT appear at x=550"
        );

        // Major horizontal lines sit at exact y = 100, 200, ..., 800 (not 600 * 900/982 = 550).
        for y in [100u32, 200, 600, 800] {
            let (r, _, _) = px(33, y);
            assert!(r > 100, "major horizontal line missing at y={y}");
        }
        assert_eq!(
            px(33, 550),
            (30, 30, 30),
            "600px unscaled horizontal line must NOT appear at y=550"
        );
    }

    #[test]
    fn downscaled_diff_changed_regions_detect_three_circles_unaffected_by_grid() {
        let src_w = 800u32;
        let src_h = 600u32;
        let make_bg = || RgbaImage {
            width: src_w,
            height: src_h,
            data: [18u8, 22, 28, 255].repeat((src_w * src_h) as usize),
        };

        let capture_rect = RectI32::new(100, 100, 900, 700);
        let opts = CaptureOptions {
            max_width: Some(400),
            max_height: Some(300),
            grid: true,
            grid_step: 100,
            ..Default::default()
        };

        // Frame 1 (dark background with grid enabled): clean frame is cached pre-grid.
        let (_, prev_clean) = finalize_capture_with_prev(
            make_bg(),
            None,
            "wgc_hw".into(),
            WindowId::new(9, 10, 11),
            capture_rect,
            capture_rect,
            capture_rect,
            96,
            &opts,
        );
        assert_eq!((prev_clean.width, prev_clean.height), (400, 300));

        // Frame 2: paint 3 circles in source coordinates (exact 2x downscale -> halves in capture_image).
        let mut frame2 = make_bg();
        let paint_circle = |img: &mut RgbaImage, cx: i32, cy: i32, r: i32, rgb: [u8; 3]| {
            for y in (cy - r).max(0)..=(cy + r).min(img.height as i32 - 1) {
                for x in (cx - r).max(0)..=(cx + r).min(img.width as i32 - 1) {
                    let dx = x - cx;
                    let dy = y - cy;
                    if dx * dx + dy * dy <= r * r {
                        let i = ((y as u32 * img.width + x as u32) * 4) as usize;
                        img.data[i] = rgb[0];
                        img.data[i + 1] = rgb[1];
                        img.data[i + 2] = rgb[2];
                        img.data[i + 3] = 255;
                    }
                }
            }
        };
        paint_circle(&mut frame2, 200, 160, 44, [245, 70, 70]); // -> (100, 80) in 400x300
        paint_circle(&mut frame2, 500, 300, 34, [70, 235, 110]); // -> (250, 150)
        paint_circle(&mut frame2, 680, 480, 24, [80, 160, 250]); // -> (340, 240)

        let (res2, clean2) = finalize_capture_with_prev(
            frame2,
            Some(&prev_clean),
            "wgc_hw".into(),
            WindowId::new(9, 10, 11),
            capture_rect,
            capture_rect,
            capture_rect,
            96,
            &opts,
        );

        let diff = res2.diff.expect("diff computed against clean previous frame");
        assert_eq!(diff.width, 400);
        assert_eq!(diff.height, 300);
        assert_eq!(
            diff.changed_regions.len(),
            3,
            "grid overlay must not pollute diff.changed_regions: {:?}",
            diff.changed_regions
        );
        let expected = [(100u32, 80u32), (250, 150), (340, 240)];
        for (region, (ex, ey)) in diff.changed_regions.iter().zip(expected) {
            assert!(
                region.cx.abs_diff(ex) <= 2 && region.cy.abs_diff(ey) <= 2,
                "expected center ({ex}, {ey}), got ({}, {})",
                region.cx,
                region.cy
            );
        }

        // Identical 3rd frame with grid=true still produces 0 changed_regions.
        let mut frame3 = make_bg();
        paint_circle(&mut frame3, 200, 160, 44, [245, 70, 70]);
        paint_circle(&mut frame3, 500, 300, 34, [70, 235, 110]);
        paint_circle(&mut frame3, 680, 480, 24, [80, 160, 250]);
        let (res3, _) = finalize_capture_with_prev(
            frame3,
            Some(&clean2),
            "wgc_hw".into(),
            WindowId::new(9, 10, 11),
            capture_rect,
            capture_rect,
            capture_rect,
            96,
            &opts,
        );
        let diff3 = res3.diff.expect("identical diff");
        assert!(diff3.changed_regions.is_empty());
        assert_eq!(diff3.changed_pixels, 0);
    }
}
