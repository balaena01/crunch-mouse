use serde::{Deserialize, Serialize};

use crate::coords::RectI32;

/// Structured pixel-level comparison between two RGBA8 frames (FR-012 / Phase 4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageDiffResult {
    pub width: u32,
    pub height: u32,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    /// Fraction of pixels exceeding per-channel threshold (`0.0..=1.0`).
    pub diff_ratio: f64,
    /// Normalized mean absolute RGB difference (`0.0..=1.0`).
    pub mean_abs_diff: f64,
    /// Structural Similarity Index on luminance (`-1.0..=1.0`, `1.0` = identical).
    pub ssim: f64,
    /// Merged bounding boxes of regions where pixels changed.
    pub changed_regions: Vec<RectI32>,
    /// True when diff exceeds noise floor and constitutes an observable visual change.
    pub meaningful_change: bool,
}

impl ImageDiffResult {
    /// Use only after comparing both complete pixel buffers for equality.
    pub fn identical(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            changed_pixels: 0,
            total_pixels: u64::from(width) * u64::from(height),
            diff_ratio: 0.0,
            mean_abs_diff: 0.0,
            ssim: 1.0,
            changed_regions: Vec::new(),
            meaningful_change: false,
        }
    }
}

/// Computes normalized SAD, changed-pixel ratio, luminance SSIM, and merged changed bounding boxes
/// between two tightly packed RGBA8 buffers of the same dimensions.
pub fn compute_image_diff(
    before_rgba: &[u8],
    after_rgba: &[u8],
    width: u32,
    height: u32,
) -> Option<ImageDiffResult> {
    let w = width as usize;
    let h = height as usize;
    let expected_len = w.checked_mul(h)?.checked_mul(4)?;
    if width == 0
        || height == 0
        || before_rgba.len() != expected_len
        || after_rgba.len() != expected_len
    {
        return None;
    }

    if before_rgba == after_rgba {
        return Some(ImageDiffResult::identical(width, height));
    }

    const PIXEL_DIFF_THRESHOLD: u32 = 12; // sum of |dR|+|dG|+|dB| > 12 avoids subpixel noise
    const TILE: usize = 16;

    let tiles_x = w.div_ceil(TILE);
    let tiles_y = h.div_ceil(TILE);
    let mut dirty_tiles = vec![false; tiles_x * tiles_y];

    let mut changed_pixels = 0u64;
    let mut sum_abs_rgb = 0u64;

    // Luminance running moments for global SSIM.
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut sum_x2 = 0.0f64;
    let mut sum_y2 = 0.0f64;
    let mut sum_xy = 0.0f64;

    for y in 0..h {
        let ty = y / TILE;
        for x in 0..w {
            let i = (y * w + x) * 4;
            let (r1, g1, b1) = (before_rgba[i], before_rgba[i + 1], before_rgba[i + 2]);
            let (r2, g2, b2) = (after_rgba[i], after_rgba[i + 1], after_rgba[i + 2]);

            let dr = u32::from(r1.abs_diff(r2));
            let dg = u32::from(g1.abs_diff(g2));
            let db = u32::from(b1.abs_diff(b2));
            let sad = dr + dg + db;
            sum_abs_rgb += u64::from(sad);

            if sad > PIXEL_DIFF_THRESHOLD {
                changed_pixels += 1;
                dirty_tiles[ty * tiles_x + (x / TILE)] = true;
            }

            let lx = 0.299 * f64::from(r1) + 0.587 * f64::from(g1) + 0.114 * f64::from(b1);
            let ly = 0.299 * f64::from(r2) + 0.587 * f64::from(g2) + 0.114 * f64::from(b2);
            sum_x += lx;
            sum_y += ly;
            sum_x2 += lx * lx;
            sum_y2 += ly * ly;
            sum_xy += lx * ly;
        }
    }

    let total_pixels = (w * h) as u64;
    let n = total_pixels as f64;
    let diff_ratio = changed_pixels as f64 / n;
    let mean_abs_diff = sum_abs_rgb as f64 / (n * 3.0 * 255.0);

    let mu_x = sum_x / n;
    let mu_y = sum_y / n;
    let var_x = (sum_x2 / n - mu_x * mu_x).max(0.0);
    let var_y = (sum_y2 / n - mu_y * mu_y).max(0.0);
    let cov_xy = sum_xy / n - mu_x * mu_y;
    let c1 = (0.01 * 255.0_f64).powi(2);
    let c2 = (0.03 * 255.0_f64).powi(2);
    let ssim = ((2.0 * mu_x * mu_y + c1) * (2.0 * cov_xy + c2))
        / ((mu_x * mu_x + mu_y * mu_y + c1) * (var_x + var_y + c2));

    let changed_regions = merge_dirty_tiles(&dirty_tiles, tiles_x, tiles_y, TILE, w, h);
    let meaningful_change = changed_pixels >= 4 && (diff_ratio >= 1e-5 || ssim < 0.9999);

    Some(ImageDiffResult {
        width,
        height,
        changed_pixels,
        total_pixels,
        diff_ratio: round6(diff_ratio),
        mean_abs_diff: round6(mean_abs_diff),
        ssim: round6(ssim.clamp(-1.0, 1.0)),
        changed_regions,
        meaningful_change,
    })
}

/// Draws crisp magenta highlight outlines around `regions` directly on an RGBA8 image buffer.
pub fn draw_diff_overlay_rgba(rgba: &mut [u8], width: u32, height: u32, regions: &[RectI32]) {
    let w = width as i32;
    let h = height as i32;
    if w <= 0 || h <= 0 || rgba.len() < (w * h * 4) as usize {
        return;
    }
    let mut set_px = |x: i32, y: i32| {
        if x >= 0 && y >= 0 && x < w && y < h {
            let i = ((y * w + x) * 4) as usize;
            rgba[i] = 255;
            rgba[i + 1] = 40;
            rgba[i + 2] = 200;
            rgba[i + 3] = 255;
        }
    };
    for r in regions {
        let l = r.left.clamp(0, w - 1);
        let t = r.top.clamp(0, h - 1);
        let ri = (r.right - 1).clamp(l, w - 1);
        let b = (r.bottom - 1).clamp(t, h - 1);
        for x in l..=ri {
            set_px(x, t);
            set_px(x, (t + 1).min(b));
            set_px(x, b);
            set_px(x, (b - 1).max(t));
        }
        for y in t..=b {
            set_px(l, y);
            set_px((l + 1).min(ri), y);
            set_px(ri, y);
            set_px((ri - 1).max(l), y);
        }
    }
}

fn merge_dirty_tiles(
    dirty: &[bool],
    tiles_x: usize,
    tiles_y: usize,
    tile: usize,
    img_w: usize,
    img_h: usize,
) -> Vec<RectI32> {
    let mut visited = vec![false; dirty.len()];
    let mut regions = Vec::new();
    let mut stack = Vec::new();

    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let idx = ty * tiles_x + tx;
            if !dirty[idx] || visited[idx] {
                continue;
            }
            visited[idx] = true;
            stack.push((tx, ty));
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (tx, ty, tx, ty);

            while let Some((cx, cy)) = stack.pop() {
                min_x = min_x.min(cx);
                min_y = min_y.min(cy);
                max_x = max_x.max(cx);
                max_y = max_y.max(cy);

                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let nx = cx as i32 + dx;
                        let ny = cy as i32 + dy;
                        if nx >= 0 && ny >= 0 && (nx as usize) < tiles_x && (ny as usize) < tiles_y
                        {
                            let nidx = ny as usize * tiles_x + nx as usize;
                            if dirty[nidx] && !visited[nidx] {
                                visited[nidx] = true;
                                stack.push((nx as usize, ny as usize));
                            }
                        }
                    }
                }
            }

            regions.push(RectI32::new(
                (min_x * tile) as i32,
                (min_y * tile) as i32,
                ((max_x + 1) * tile).min(img_w) as i32,
                ((max_y + 1) * tile).min(img_h) as i32,
            ));
        }
    }
    regions
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}
