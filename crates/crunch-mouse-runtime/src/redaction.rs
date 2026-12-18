//! Fail-closed masking of secure (password) input fields in images returned to agents.
//!
//! Order inside [`crate::FrameCache::render`]: the backend crops the full-resolution frame to
//! `capture_rect`, the regions are painted solid black on that full-resolution raster, and only
//! then does the frame get resized, diffed, cached, annotated with the grid and encoded. Every
//! derived artefact (patches, pixel digests, diff regions, cached bases) is therefore computed
//! from the masked pixels.
//!
//! Regions are given in the same desktop coordinate space as `WindowInfo::window_rect`
//! (physical pixels on Windows and X11, points on macOS). The raster-to-rectangle ratio is used
//! for the mapping, so Retina scale, DPI and DWM frame offsets need no special handling.
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crunch_mouse_core::{RectI32, RedactionReport};

use crate::image_ops::RgbaImage;

/// Upper bound for one secure-field scan. A scan that has not finished by then withholds the
/// image instead of releasing unchecked pixels.
pub const SECURE_SCAN_BUDGET: Duration = Duration::from_millis(1_200);
/// More regions than this is treated as an unreliable detector result.
pub const MAX_SECURE_REGIONS: usize = 256;
/// Extra margin in desktop units around each region (focus rings, carets, rounding).
pub const SECURE_REGION_PAD: i32 = 2;

/// Result of asking a platform for the secure input fields of one window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecureFieldScan {
    /// The platform cannot detect secure fields for this window at all (for example no
    /// accessibility bus). The image is released without a redaction report.
    Unsupported,
    /// The detector finished. `regions` may be empty.
    Complete {
        source: &'static str,
        regions: Vec<RectI32>,
    },
    /// The detector was expected to work but failed or was cut short. Fail closed.
    Failed { reason: String },
}

impl SecureFieldScan {
    pub fn failed(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
        }
    }
}

/// What to do with one frame, decided from a scan and the frame's desktop rectangle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedactionPlan {
    /// No detector for this window. Release without a report.
    Unchecked,
    /// Paint these regions (already clipped to the capture rectangle; may be empty).
    Mask {
        source: &'static str,
        regions: Vec<RectI32>,
    },
    /// Do not release any pixels.
    Withhold { reason: String },
}

pub fn withheld_reason(detail: &str) -> String {
    format!(
        "Secure input fields could not be checked, so no image was returned ({detail}). / パスワード欄を確認できなかったため画像を返しませんでした（{detail}）。"
    )
}

pub fn plan_redaction(scan: &SecureFieldScan, capture_rect: RectI32) -> RedactionPlan {
    match scan {
        SecureFieldScan::Unsupported => RedactionPlan::Unchecked,
        SecureFieldScan::Failed { reason } => RedactionPlan::Withhold {
            reason: withheld_reason(reason),
        },
        SecureFieldScan::Complete { regions, .. } if regions.len() > MAX_SECURE_REGIONS => {
            RedactionPlan::Withhold {
                reason: withheld_reason("too many secure fields"),
            }
        }
        SecureFieldScan::Complete { source, regions } => {
            if capture_rect.is_empty() {
                return RedactionPlan::Withhold {
                    reason: withheld_reason("empty capture bounds"),
                };
            }
            let regions = regions
                .iter()
                .filter(|r| !r.is_empty())
                .filter_map(|r| padded(*r).intersect(&capture_rect))
                .filter(|r| !r.is_empty())
                .collect();
            RedactionPlan::Mask { source, regions }
        }
    }
}

fn padded(r: RectI32) -> RectI32 {
    RectI32::new(
        r.left.saturating_sub(SECURE_REGION_PAD),
        r.top.saturating_sub(SECURE_REGION_PAD),
        r.right.saturating_add(SECURE_REGION_PAD),
        r.bottom.saturating_add(SECURE_REGION_PAD),
    )
}

/// Map a desktop rectangle to raster pixels `[x0, x1) x [y0, y1)`, rounding outward so a
/// fractional Retina/DPI edge is always covered. Returns `None` when nothing is visible.
pub fn map_region_to_raster(
    region: RectI32,
    capture_rect: RectI32,
    width: u32,
    height: u32,
) -> Option<(u32, u32, u32, u32)> {
    if capture_rect.is_empty() || width == 0 || height == 0 {
        return None;
    }
    let axis = |lo: i32, hi: i32, origin: i32, span: i32, pixels: u32| {
        let span = i64::from(span);
        let pixels = i64::from(pixels);
        let a = (i64::from(lo) - i64::from(origin)) * pixels;
        let b = (i64::from(hi) - i64::from(origin)) * pixels;
        let start = a.div_euclid(span).clamp(0, pixels);
        let end = (-(-b).div_euclid(span)).clamp(0, pixels);
        (start < end).then_some((start as u32, end as u32))
    };
    let (x0, x1) = axis(
        region.left,
        region.right,
        capture_rect.left,
        capture_rect.width(),
        width,
    )?;
    let (y0, y1) = axis(
        region.top,
        region.bottom,
        capture_rect.top,
        capture_rect.height(),
        height,
    )?;
    Some((x0, y0, x1, y1))
}

/// Paint every region solid opaque black. Returns how many regions touched the raster.
pub fn mask_regions(img: &mut RgbaImage, capture_rect: RectI32, regions: &[RectI32]) -> u32 {
    if !img.valid() {
        return 0;
    }
    let row_bytes = img.width as usize * 4;
    let mut painted = 0;
    for region in regions {
        let Some((x0, y0, x1, y1)) =
            map_region_to_raster(*region, capture_rect, img.width, img.height)
        else {
            continue;
        };
        for y in y0 as usize..y1 as usize {
            let row = &mut img.data[y * row_bytes..(y + 1) * row_bytes];
            for px in row[x0 as usize * 4..x1 as usize * 4].as_chunks_mut::<4>().0 {
                *px = [0, 0, 0, 255];
            }
        }
        painted += 1;
    }
    painted
}

/// Rendezvous between a scan running next to the capture and the renderer that must not
/// encode pixels before the scan answers. The first published result wins.
pub struct RedactionGate {
    started: Instant,
    budget: Duration,
    slot: Mutex<Option<(SecureFieldScan, u32)>>,
    ready: Condvar,
}

impl RedactionGate {
    pub fn new(budget: Duration) -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            budget,
            slot: Mutex::new(None),
            ready: Condvar::new(),
        })
    }

    pub fn publish(&self, scan: SecureFieldScan) {
        let elapsed = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX);
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some((scan, elapsed));
            self.ready.notify_all();
        }
    }

    /// Wait for the scan until the budget is spent. A missing answer is a failure.
    pub fn wait(&self) -> (SecureFieldScan, u32) {
        let deadline = self.started + self.budget;
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(found) = slot.as_ref() {
                return found.clone();
            }
            let now = Instant::now();
            if now >= deadline {
                let elapsed = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX);
                return (SecureFieldScan::failed("detector timed out"), elapsed);
            }
            slot = self
                .ready
                .wait_timeout(slot, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Outcome recorded on a frame request once a renderer consulted the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedactionOutcome {
    Unchecked,
    Masked(RedactionReport),
    Withheld(String),
}

/// Apply the gate to a full-resolution frame. Copies the buffer only when something is painted.
pub(crate) fn apply_gate(
    gate: &RedactionGate,
    img: Arc<RgbaImage>,
    capture_rect: RectI32,
) -> (Option<Arc<RgbaImage>>, RedactionOutcome) {
    let (scan, scan_ms) = gate.wait();
    match plan_redaction(&scan, capture_rect) {
        RedactionPlan::Unchecked => (Some(img), RedactionOutcome::Unchecked),
        RedactionPlan::Withhold { reason } => (None, RedactionOutcome::Withheld(reason)),
        RedactionPlan::Mask { source, regions } => {
            let mut img = img;
            let painted = if regions.is_empty() {
                0
            } else {
                mask_regions(Arc::make_mut(&mut img), capture_rect, &regions)
            };
            (
                Some(img),
                RedactionOutcome::Masked(RedactionReport {
                    source: source.into(),
                    masked_regions: painted,
                    scan_ms,
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(w: u32, h: u32) -> RgbaImage {
        RgbaImage {
            width: w,
            height: h,
            data: vec![255; (w * h * 4) as usize],
        }
    }

    fn is_black(img: &RgbaImage, x: u32, y: u32) -> bool {
        let i = ((y * img.width + x) * 4) as usize;
        img.data[i..i + 4] == [0, 0, 0, 255]
    }

    #[test]
    fn maps_retina_dpi_and_negative_origins_outward() {
        // 100x50 points captured as a 2x Retina raster at a negative desktop origin.
        let cap = RectI32::new(-300, -40, -200, 10);
        let field = RectI32::new(-290, -30, -261, -21);
        assert_eq!(
            map_region_to_raster(field, cap, 200, 100),
            Some((20, 20, 78, 38))
        );
        // 150% DPI: a field edge at a fractional raster position is rounded outward.
        let cap = RectI32::new(0, 0, 200, 100);
        assert_eq!(
            map_region_to_raster(RectI32::new(1, 1, 3, 3), cap, 300, 150),
            Some((1, 1, 5, 5))
        );
        // Fully outside or zero-sized rasters never paint.
        assert_eq!(
            map_region_to_raster(RectI32::new(500, 0, 600, 10), cap, 300, 150),
            None
        );
        assert_eq!(map_region_to_raster(field, cap, 0, 10), None);
    }

    #[test]
    fn plan_clips_pads_and_fails_closed() {
        let cap = RectI32::new(100, 100, 300, 200);
        let scan = SecureFieldScan::Complete {
            source: "test",
            regions: vec![
                RectI32::new(150, 120, 250, 140),
                RectI32::new(290, 190, 400, 260),
                RectI32::new(0, 0, 10, 10),
                RectI32::default(),
            ],
        };
        assert_eq!(
            plan_redaction(&scan, cap),
            RedactionPlan::Mask {
                source: "test",
                regions: vec![
                    RectI32::new(148, 118, 252, 142),
                    RectI32::new(288, 188, 300, 200)
                ],
            }
        );
        assert!(matches!(
            plan_redaction(&SecureFieldScan::failed("uia timeout"), cap),
            RedactionPlan::Withhold { reason } if reason.contains("uia timeout")
        ));
        let flood = SecureFieldScan::Complete {
            source: "test",
            regions: vec![RectI32::new(0, 0, 1, 1); MAX_SECURE_REGIONS + 1],
        };
        assert!(matches!(
            plan_redaction(&flood, cap),
            RedactionPlan::Withhold { .. }
        ));
        assert_eq!(
            plan_redaction(&SecureFieldScan::Unsupported, cap),
            RedactionPlan::Unchecked
        );
        assert!(matches!(
            plan_redaction(
                &SecureFieldScan::Complete {
                    source: "test",
                    regions: vec![]
                },
                RectI32::default()
            ),
            RedactionPlan::Withhold { .. }
        ));
    }

    #[test]
    fn masks_only_the_mapped_pixels() {
        let mut img = white(40, 20);
        let cap = RectI32::new(10, 10, 30, 20); // 2x raster
        let painted = mask_regions(&mut img, cap, &[RectI32::new(12, 12, 14, 13)]);
        assert_eq!(painted, 1);
        for y in 0..20 {
            for x in 0..40 {
                let inside = (4..8).contains(&x) && (4..6).contains(&y);
                assert_eq!(is_black(&img, x, y), inside, "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn gate_times_out_closed_and_first_answer_wins() {
        let gate = RedactionGate::new(Duration::from_millis(20));
        let (scan, _) = gate.wait();
        assert!(matches!(scan, SecureFieldScan::Failed { .. }));

        let gate = RedactionGate::new(Duration::from_secs(5));
        let worker = Arc::clone(&gate);
        let t = std::thread::spawn(move || {
            worker.publish(SecureFieldScan::Complete {
                source: "test",
                regions: vec![],
            });
            worker.publish(SecureFieldScan::failed("late"));
        });
        let (scan, _) = gate.wait();
        t.join().unwrap();
        assert!(matches!(scan, SecureFieldScan::Complete { .. }));
    }

    #[test]
    fn apply_gate_copies_only_when_painting() {
        let img = Arc::new(white(10, 10));
        let cap = RectI32::new(0, 0, 10, 10);
        let gate = RedactionGate::new(Duration::from_secs(1));
        gate.publish(SecureFieldScan::Complete {
            source: "t",
            regions: vec![],
        });
        let (out, outcome) = apply_gate(&gate, Arc::clone(&img), cap);
        assert!(Arc::ptr_eq(&out.unwrap(), &img));
        assert!(matches!(outcome, RedactionOutcome::Masked(r) if r.masked_regions == 0));

        let gate = RedactionGate::new(Duration::from_secs(1));
        gate.publish(SecureFieldScan::Complete {
            source: "t",
            regions: vec![RectI32::new(4, 4, 5, 5)],
        });
        let (out, outcome) = apply_gate(&gate, Arc::clone(&img), cap);
        let out = out.unwrap();
        assert!(!Arc::ptr_eq(&out, &img), "shared worker frame must stay clean");
        assert!(is_black(&out, 4, 4) && is_black(&out, 2, 2) && !is_black(&out, 1, 1));
        assert!(!is_black(&img, 4, 4));
        assert!(matches!(outcome, RedactionOutcome::Masked(r) if r.masked_regions == 1));

        let gate = RedactionGate::new(Duration::from_secs(1));
        gate.publish(SecureFieldScan::failed("boom"));
        let (out, outcome) = apply_gate(&gate, img, cap);
        assert!(out.is_none());
        assert!(matches!(outcome, RedactionOutcome::Withheld(_)));
    }
}
