//! Bounded clean-frame history. A delta is valid only for the explicitly acknowledged base.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    compute_image_diff, CaptureResult, CaptureStatus, CaptureTarget, EngineState, ImageFormat,
    RectI32, RedactionReport, SizeU32, SnapshotMeta, WindowId,
};
use serde::Serialize;

use crate::image_ops::{
    crop_rgba, downscaled, encode_annotated, fnv1a_64, CaptureOptions, RgbaImage,
};
use crate::redaction::{apply_gate, RedactionGate, RedactionOutcome, SecureFieldScan};

const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_ENTRIES: usize = 16;
const CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct DeliveryOptions {
    pub include_image: bool,
    pub include_diff: bool,
    pub since_snapshot_id: Option<String>,
    pub allow_patch: bool,
}

impl Default for DeliveryOptions {
    fn default() -> Self {
        Self {
            include_image: true,
            include_diff: true,
            since_snapshot_id: None,
            allow_patch: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameTransfer {
    Full,
    MetadataOnly,
    Unchanged {
        base_snapshot_id: String,
    },
    Patch {
        base_snapshot_id: String,
        rect: RectI32,
    },
    Unavailable,
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    agent: String,
    cursor: Option<String>,
    target: CaptureTarget,
    generation: (u64, u64),
}

/// One capture request. The snapshot ID is published only after successful authorization
/// and registration. Standalone callers can still use the legacy full-image methods.
pub struct FrameRequest {
    scope: Scope,
    options: DeliveryOptions,
    id: Arc<OnceLock<String>>,
    transfer: OnceLock<FrameTransfer>,
    redaction: Option<Arc<RedactionGate>>,
    redaction_outcome: OnceLock<RedactionOutcome>,
}

impl FrameRequest {
    pub fn full(target: &CaptureTarget) -> Self {
        Self::new("", None, target, (0, 0), DeliveryOptions::default())
    }

    /// Require secure-field masking for every image rendered for this request.
    pub fn with_redaction(mut self, gate: Arc<RedactionGate>) -> Self {
        self.redaction = Some(gate);
        self
    }

    /// True when pixels must pass the secure-field gate. Backends must not bypass
    /// [`FrameCache::render`] (for example with a pre-encoded image) unless they call
    /// [`Self::record_direct_release`] after a clean scan.
    pub fn requires_redaction(&self) -> bool {
        self.redaction.is_some()
    }

    /// Lets a backend that detects secure fields itself (CDP) answer the gate.
    pub fn publish_secure_fields(&self, scan: SecureFieldScan) {
        if let Some(gate) = &self.redaction {
            gate.publish(scan);
        }
    }

    /// For backends that return encoder output directly: succeeds only when the gate reports
    /// a completed scan with nothing to paint inside `capture_rect`.
    pub fn record_direct_release(&self, capture_rect: RectI32) -> bool {
        let Some(gate) = &self.redaction else {
            return true;
        };
        let (scan, scan_ms) = gate.wait();
        match crate::redaction::plan_redaction(&scan, capture_rect) {
            crate::redaction::RedactionPlan::Mask { source, regions } if regions.is_empty() => {
                let _ = self
                    .redaction_outcome
                    .set(RedactionOutcome::Masked(RedactionReport {
                        source: source.into(),
                        masked_regions: 0,
                        scan_ms,
                    }));
                true
            }
            crate::redaction::RedactionPlan::Unchecked => {
                let _ = self.redaction_outcome.set(RedactionOutcome::Unchecked);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn redaction_outcome(&self) -> Option<&RedactionOutcome> {
        self.redaction_outcome.get()
    }

    pub(crate) fn new(
        agent: &str,
        cursor: Option<&str>,
        target: &CaptureTarget,
        generation: (u64, u64),
        options: DeliveryOptions,
    ) -> Self {
        Self {
            scope: Scope {
                agent: agent.into(),
                cursor: cursor.map(str::to_owned),
                target: target.clone(),
                generation,
            },
            options,
            id: Arc::new(OnceLock::new()),
            transfer: OnceLock::new(),
            redaction: None,
            redaction_outcome: OnceLock::new(),
        }
    }

    pub(crate) fn direct_encoded_image(&self, options: &CaptureOptions) -> bool {
        self.options.include_image
            && !self.options.include_diff
            && self.options.since_snapshot_id.is_none()
            && !self.options.allow_patch
            && !options.grid
            && !options.include_diff_overlay
            && options.max_width.is_none()
            && options.max_height.is_none()
    }

    pub(crate) fn complete(&self, result: &mut CaptureResult) -> FrameTransfer {
        let Some(meta) = &result.meta else {
            return FrameTransfer::Unavailable;
        };
        if !self.options.include_image {
            result.png_bytes.clear();
            return FrameTransfer::MetadataOnly;
        }
        let _ = self.id.set(meta.snapshot_id.clone());
        self.transfer.get().cloned().unwrap_or(FrameTransfer::Full)
    }
}

struct CachedFrame {
    scope: Scope,
    id: Arc<OnceLock<String>>,
    meta: SnapshotMeta,
    method: String,
    options: CaptureOptions,
    clean: Arc<RgbaImage>,
    digest: u64,
    created: Instant,
}

#[derive(Default)]
pub struct FrameCache {
    entries: Mutex<HashMap<WindowId, Arc<CachedFrame>>>,
}

impl FrameCache {
    pub fn invalidate(&self, id: WindowId) {
        self.entries.lock().unwrap().remove(&id);
    }

    pub fn active_count(&self) -> usize {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, f| f.created.elapsed() < CACHE_TTL);
        entries.len()
    }

    fn store(&self, frame: CachedFrame) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|id, f| *id != frame.meta.window_id && f.created.elapsed() < CACHE_TTL);
        if frame.clean.data.len() > CACHE_BYTES {
            return;
        }
        let mut bytes =
            entries.values().map(|f| f.clean.data.len()).sum::<usize>() + frame.clean.data.len();
        while entries.len() >= CACHE_ENTRIES || bytes > CACHE_BYTES {
            let Some(old) = entries
                .iter()
                .min_by_key(|(_, f)| f.created)
                .map(|(id, _)| *id)
            else {
                break;
            };
            if let Some(removed) = entries.remove(&old) {
                bytes -= removed.clean.data.len();
            }
        }
        entries.insert(frame.meta.window_id, Arc::new(frame));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        request: &FrameRequest,
        img: impl Into<Arc<RgbaImage>>,
        method: String,
        window_id: WindowId,
        window_rect: RectI32,
        client_rect: RectI32,
        capture_rect: RectI32,
        dpi: u32,
        options: &CaptureOptions,
    ) -> CaptureResult {
        self.render_with_png(
            request,
            img,
            method,
            window_id,
            window_rect,
            client_rect,
            capture_rect,
            dpi,
            options,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_with_png(
        &self,
        request: &FrameRequest,
        img: impl Into<Arc<RgbaImage>>,
        method: String,
        window_id: WindowId,
        window_rect: RectI32,
        client_rect: RectI32,
        capture_rect: RectI32,
        dpi: u32,
        options: &CaptureOptions,
        source: Option<Vec<u8>>,
    ) -> CaptureResult {
        let img = img.into();
        let original_size = (img.width, img.height);
        if !img.valid() || capture_rect.is_empty() {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "Invalid frame bounds / 画像の範囲が不正です".into(),
            });
        }
        // Secure-field masking runs on the full-resolution crop, before resize, diff,
        // caching, grid annotation and encoding.
        let mut report = None;
        let (img, source) = match &request.redaction {
            None => (img, source),
            Some(gate) => {
                let (masked, outcome) = apply_gate(gate, img, capture_rect);
                let _ = request.redaction_outcome.set(outcome.clone());
                match (masked, outcome) {
                    (Some(img), RedactionOutcome::Masked(r)) => {
                        let painted = r.masked_regions > 0;
                        report = Some(r);
                        // Never reuse the encoder output of unmasked pixels.
                        (img, if painted { None } else { source })
                    }
                    (Some(img), _) => (img, source),
                    (None, RedactionOutcome::Withheld(reason)) => {
                        self.invalidate(window_id);
                        return CaptureResult::failed(CaptureStatus::Unavailable { reason });
                    }
                    (None, _) => {
                        self.invalidate(window_id);
                        return CaptureResult::failed(CaptureStatus::Unavailable {
                            reason: crate::redaction::withheld_reason("no result"),
                        });
                    }
                }
            }
        };
        let img = downscaled(&img, options.max_width, options.max_height)
            .map(Arc::new)
            .unwrap_or(img);
        let meta = SnapshotMeta {
            snapshot_id: String::new(),
            window_id,
            window_rect,
            client_rect,
            capture_rect,
            image_size: SizeU32::new(img.width, img.height),
            dpi,
            generation: 0,
            captured_at_ms: EngineState::now_ms(),
        };
        fn source_name(name: &str) -> &str {
            name.trim_end_matches("_cold").trim_end_matches("_pooled")
        }
        let previous = self
            .entries
            .lock()
            .unwrap()
            .get(&window_id)
            .cloned()
            .filter(|f| {
                f.scope == request.scope
                    && f.created.elapsed() < CACHE_TTL
                    && source_name(&f.method) == source_name(&method)
                    && f.meta.window_rect == window_rect
                    && f.meta.client_rect == client_rect
                    && f.meta.capture_rect == capture_rect
                    && f.meta.dpi == dpi
                    && f.meta.image_size == meta.image_size
            });
        let same = previous.as_ref().filter(|f| f.clean.data == img.data);
        let digest = same
            .map(|f| f.digest)
            .unwrap_or_else(|| fnv1a_64(&img.data));
        let diff = if request.options.include_diff || options.include_diff_overlay {
            if same.is_some() {
                Some(crunch_mouse_core::ImageDiffResult::identical(
                    img.width, img.height,
                ))
            } else {
                previous.as_ref().and_then(|f| {
                    compute_image_diff(&f.clean.data, &img.data, img.width, img.height)
                })
            }
        } else {
            None
        };
        let base = previous.as_ref().filter(|f| {
            request.options.since_snapshot_id.is_some()
                && f.id.get() == request.options.since_snapshot_id.as_ref()
                && f.options == *options
                && !options.grid
                && !options.include_diff_overlay
        });
        let mut transfer = FrameTransfer::Full;
        let mut patch = None;
        if !request.options.include_image {
            transfer = FrameTransfer::MetadataOnly;
        } else if let Some(prev) = base {
            let base_snapshot_id = prev.id.get().cloned().unwrap_or_default();
            if same.is_some() {
                transfer = FrameTransfer::Unchanged { base_snapshot_id };
            } else if request.options.allow_patch && options.format == ImageFormat::Png {
                if let Some(rect) = exact_dirty_bounds(&prev.clean, &img) {
                    let area = i64::from(rect.width()) * i64::from(rect.height());
                    if area * 2 <= i64::from(img.width) * i64::from(img.height) {
                        patch = crop_rgba(
                            &img,
                            rect.left as u32,
                            rect.top as u32,
                            rect.width() as u32,
                            rect.height() as u32,
                        );
                        if patch.is_some() {
                            transfer = FrameTransfer::Patch {
                                base_snapshot_id,
                                rect,
                            };
                        }
                    }
                }
            }
        }
        let bytes = match transfer {
            FrameTransfer::MetadataOnly | FrameTransfer::Unchanged { .. } => Vec::new(),
            FrameTransfer::Full
                if source.is_some()
                    && original_size == (img.width, img.height)
                    && options.format == ImageFormat::Png
                    && !options.grid
                    && !options.include_diff_overlay =>
            {
                source.unwrap_or_default()
            }
            _ => match encode_annotated(
                patch.as_ref().unwrap_or(&img),
                diff.as_ref(),
                client_rect,
                capture_rect,
                options,
            ) {
                Ok(bytes) => bytes,
                Err(reason) => return CaptureResult::failed(CaptureStatus::Unavailable { reason }),
            },
        };
        let _ = request.transfer.set(transfer);
        if request.options.include_image && window_id.native_id() != 0 {
            let clean = same.map(|f| Arc::clone(&f.clean)).unwrap_or(img);
            self.store(CachedFrame {
                scope: request.scope.clone(),
                id: Arc::clone(&request.id),
                meta: meta.clone(),
                method: method.clone(),
                options: options.clone(),
                clean,
                digest,
                created: Instant::now(),
            });
        }
        CaptureResult {
            status: CaptureStatus::Captured { method },
            meta: Some(meta),
            png_bytes: bytes,
            mime_type: options.format.mime_type().into(),
            pixel_digest: Some(digest),
            diff,
            redaction: report,
        }
    }
}

/// Lossless patches must include alpha and sub-threshold changes ignored by visual SSIM.
fn exact_dirty_bounds(previous: &RgbaImage, current: &RgbaImage) -> Option<RectI32> {
    let row_bytes = current.width as usize * 4;
    let mut bounds = RectI32::new(current.width as i32, current.height as i32, 0, 0);
    for (y, (old, new)) in previous
        .data
        .chunks_exact(row_bytes)
        .zip(current.data.chunks_exact(row_bytes))
        .enumerate()
    {
        if old == new {
            continue;
        }
        let left = old.iter().zip(new).position(|(a, b)| a != b)? / 4;
        let right = old.iter().zip(new).rposition(|(a, b)| a != b)? / 4 + 1;
        bounds.left = bounds.left.min(left as i32);
        bounds.right = bounds.right.max(right as i32);
        bounds.top = bounds.top.min(y as i32);
        bounds.bottom = y as i32 + 1;
    }
    (!bounds.is_empty()).then_some(bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{crop_to_bounds, image_ops::decode_png_to_rgba};

    fn synthetic() -> RgbaImage {
        let mut data = Vec::with_capacity(320 * 180 * 4);
        for y in 0..180 {
            for x in 0..320 {
                data.extend_from_slice(&[(x / 8) as u8, (y / 4) as u8, ((x + y) / 16) as u8, 255]);
            }
        }
        RgbaImage {
            width: 320,
            height: 180,
            data,
        }
    }

    fn send(
        cache: &FrameCache,
        frame: RgbaImage,
        name: &str,
        agent: &str,
        base: Option<&str>,
        include_image: bool,
        opts: &CaptureOptions,
    ) -> (CaptureResult, FrameTransfer) {
        let request = FrameRequest::new(
            agent,
            Some("cursor"),
            &CaptureTarget::Client,
            (0, 0),
            DeliveryOptions {
                include_image,
                include_diff: false,
                since_snapshot_id: base.map(str::to_owned),
                allow_patch: true,
            },
        );
        let rect = RectI32::new(50, 50, 370, 230);
        let mut result = cache.render(
            &request,
            frame,
            "fixture".into(),
            WindowId::new(1, 1, 1),
            rect,
            rect,
            rect,
            96,
            opts,
        );
        result.meta.as_mut().unwrap().snapshot_id = name.into();
        let transfer = request.complete(&mut result);
        (result, transfer)
    }

    #[test]
    fn lossless_delta_includes_alpha_and_one_level_color_changes() {
        let cache = FrameCache::default();
        let opts = CaptureOptions::default();
        let (full, mode) = send(&cache, synthetic(), "a", "one", None, true, &opts);
        assert_eq!(mode, FrameTransfer::Full);
        let mut before = decode_png_to_rgba(&full.png_bytes).unwrap();
        let (same, mode) = send(&cache, synthetic(), "b", "one", Some("a"), true, &opts);
        assert_eq!(
            mode,
            FrameTransfer::Unchanged {
                base_snapshot_id: "a".into()
            }
        );
        assert_eq!(same.png_bytes.len(), 0);
        let mut changed = synthetic();
        changed.data[(40 * 320 + 60) * 4 + 3] -= 1;
        changed.data[(42 * 320 + 63) * 4 + 1] += 1;
        let (patch, mode) = send(&cache, changed.clone(), "c", "one", Some("b"), true, &opts);
        let FrameTransfer::Patch {
            rect,
            base_snapshot_id,
        } = mode
        else {
            panic!()
        };
        assert_eq!(base_snapshot_id, "b");
        assert_eq!(rect, RectI32::new(60, 40, 64, 43));
        assert_eq!(patch.meta.unwrap().image_size, SizeU32::new(320, 180));
        let delta = decode_png_to_rgba(&patch.png_bytes).unwrap();
        for (y, row) in delta
            .data
            .chunks_exact(delta.width as usize * 4)
            .enumerate()
        {
            let start = ((y + rect.top as usize) * 320 + rect.left as usize) * 4;
            before.data[start..start + row.len()].copy_from_slice(row);
        }
        assert_eq!(before.data, changed.data);
        let (complete, _) = send(&cache, changed, "d", "one", None, true, &opts);
        println!("320x180 PNG full={} identical={} patch={} full_after={} base64_patch={} base64_after={}",
            full.png_bytes.len(), same.png_bytes.len(), patch.png_bytes.len(), complete.png_bytes.len(),
            patch.png_bytes.len().div_ceil(3) * 4, complete.png_bytes.len().div_ceil(3) * 4);
        assert!(patch.png_bytes.len() < complete.png_bytes.len());
    }

    #[test]
    fn metadata_and_incompatible_bases_never_become_patches() {
        let cache = FrameCache::default();
        let opts = CaptureOptions::default();
        let (result, mode) = send(&cache, synthetic(), "a", "one", None, false, &opts);
        assert!(result.png_bytes.is_empty() && result.meta.is_some());
        assert_eq!(mode, FrameTransfer::MetadataOnly);
        assert_eq!(cache.active_count(), 0);
        for (next, user, base) in [
            ("b", "one", "a"),
            ("c", "two", "b"),
            ("d", "two", "expired"),
        ] {
            assert_eq!(
                send(&cache, synthetic(), next, user, Some(base), true, &opts).1,
                FrameTransfer::Full
            );
        }
        let annotated = CaptureOptions {
            grid: true,
            ..Default::default()
        };
        assert_eq!(
            send(&cache, synthetic(), "e", "two", Some("d"), true, &annotated).1,
            FrameTransfer::Full
        );
        cache.invalidate(WindowId::new(1, 1, 1));
        assert_eq!(cache.active_count(), 0);
    }

    #[test]
    fn shared_frames_reuse_the_worker_buffer_until_a_crop_or_resize() {
        let img = Arc::new(synthetic());
        let surface = RectI32::new(-200, 5, 120, 185);
        let shared = crate::image_ops::crop_shared(Arc::clone(&img), surface, surface).unwrap();
        assert!(Arc::ptr_eq(&shared, &img));
        let cache = FrameCache::default();
        let request = FrameRequest::full(&CaptureTarget::Window);
        let id = WindowId::new(1, 1, 1);
        cache.render(
            &request,
            shared,
            "mock".into(),
            id,
            surface,
            surface,
            surface,
            96,
            &CaptureOptions::default(),
        );
        assert!(Arc::ptr_eq(&img, &cache.entries.lock().unwrap()[&id].clean));
        let region =
            crate::image_ops::crop_shared(Arc::clone(&img), surface, RectI32::new(0, 5, 20, 16))
                .unwrap();
        assert_eq!(region.data.len(), 20 * 11 * 4);
        let scaled = downscaled(&img, Some(160), None).unwrap();
        assert_eq!((scaled.width, scaled.height), (160, 90));
    }

    #[test]
    fn jpeg_rgba_input_matches_the_rgb_reference() {
        let img = synthetic();
        let mut rgb = Vec::new();
        for pixel in img.data.as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
        }
        let mut expected = Vec::new();
        jpeg_encoder::Encoder::new(&mut expected, 81)
            .encode(
                &rgb,
                img.width as u16,
                img.height as u16,
                jpeg_encoder::ColorType::Rgb,
            )
            .unwrap();
        let direct = crate::encode_jpeg(&img, 81).unwrap();
        assert_eq!(direct, expected);
        println!(
            "JPEG identical bytes={} intermediate RGB bytes avoided={}",
            direct.len(),
            rgb.len()
        );
    }

    #[test]
    fn logical_crop_accounts_for_retina_scale_and_negative_origin() {
        let surface = RectI32::new(-160, -90, 0, 0);
        let img = synthetic();
        let expected = img.data[(20 * 320 + 40) * 4..][..4].to_vec();
        let part = crop_to_bounds(img, surface, RectI32::new(-140, -80, -110, -60)).unwrap();
        assert_eq!((part.width, part.height), (60, 40));
        assert_eq!(part.data[..4], expected);
        assert!(crop_to_bounds(synthetic(), surface, RectI32::new(-1, -1, 1, 2)).is_none());
    }

    #[test]
    fn small_encode_comparison() {
        let img = synthetic();
        let cache = FrameCache::default();
        let opts = CaptureOptions::default();
        for (label, base, include) in [
            ("full", None, true),
            ("metadata", None, false),
            ("unchanged", Some("frame"), true),
        ] {
            let start = Instant::now();
            let mut bytes = 0;
            for _ in 0..3 {
                let (capture, _) = send(&cache, img.clone(), "frame", "one", base, include, &opts);
                bytes += capture.png_bytes.len();
            }
            println!(
                "debug 320x180 {label} 3 frames: {} us, {bytes} bytes",
                start.elapsed().as_micros()
            );
        }
    }
}
