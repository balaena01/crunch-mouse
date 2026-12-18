//! Secure-field masking through the public runtime: masking position across a 2x raster,
//! crop, resize and grid, plus every fail-closed path. In-memory fixtures only.
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crunch_mouse_core::*;
use crunch_mouse_runtime::image_ops::decode_png_to_rgba;
use crunch_mouse_runtime::*;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Field,
    Fail,
    Slow,
    Panic,
    Bypass,
    Unsupported,
}

struct Fixture {
    mode: Mode,
    scans: Arc<AtomicUsize>,
    frames: FrameCache,
}

const FIELD: RectI32 = RectI32::new(1100, 600, 1200, 620);

fn window() -> WindowInfo {
    let id = WindowId::from_native(501, 77, 9);
    WindowInfo {
        window_id: id,
        canonical_id: id.canonical(),
        hwnd: id.native_id(),
        pid: id.pid,
        process_start_time_100ns: id.process_start_time_100ns,
        app_name: "fixture".into(),
        title: "Sign in".into(),
        class_name: "Mock".into(),
        window_rect: RectI32::new(1000, 500, 1400, 800),
        client_rect: RectI32::new(1010, 530, 1390, 790),
        dpi: 192,
        visible: true,
        minimized: false,
        owner_agent: None,
        available_backends: vec![BackendKind::AppAdapter],
        is_elevated: Some(false),
    }
}

impl PlatformBackend for Fixture {
    fn platform_name(&self) -> &'static str {
        "fixture"
    }
    fn platform_capabilities(&self) -> PlatformCapabilities {
        StubPlatformBackend::new("fixture").platform_capabilities()
    }
    fn list_windows(
        &self,
        _: bool,
        _: &HashSet<u64>,
        _: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        vec![window()]
    }
    fn resolve_window(
        &self,
        id: WindowId,
        owner: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        let mut w = window();
        (w.window_id == id).then(|| {
            w.owner_agent = owner(id);
            w
        })
    }
    fn get_ui_tree(&self, _: &WindowInfo, _: usize, _: usize) -> Result<UiTreeSnapshot, CoreError> {
        Err(CoreError::TargetMismatch)
    }
    fn supports_secure_field_scan(&self) -> bool {
        self.mode != Mode::Unsupported
    }
    fn secure_field_regions(&self, _: &WindowInfo, budget: Duration) -> SecureFieldScan {
        self.scans.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            Mode::Field | Mode::Bypass | Mode::Unsupported => SecureFieldScan::Complete {
                source: "fixture",
                regions: vec![FIELD],
            },
            Mode::Fail => SecureFieldScan::failed("provider gone"),
            Mode::Slow => {
                std::thread::sleep(budget + Duration::from_millis(300));
                SecureFieldScan::Complete {
                    source: "fixture",
                    regions: vec![],
                }
            }
            Mode::Panic => panic!("detector bug"),
        }
    }
    fn capture(&self, w: Option<&WindowInfo>, t: &CaptureTarget, o: &CaptureOptions) -> CaptureResult {
        self.capture_for_delivery(w, t, o, &FrameRequest::full(t))
    }
    fn capture_for_delivery(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
        request: &FrameRequest,
    ) -> CaptureResult {
        let win = window.unwrap();
        // A 2x (Retina-like) raster of the whole window.
        let surface = win.window_rect;
        let raster = RgbaImage {
            width: surface.width() as u32 * 2,
            height: surface.height() as u32 * 2,
            data: vec![255; (surface.width() * surface.height() * 16) as usize],
        };
        if self.mode == Mode::Bypass {
            let mut result = FrameCache::default().render(
                &FrameRequest::full(target),
                raster,
                "bypass".into(),
                win.window_id,
                win.window_rect,
                win.client_rect,
                surface,
                win.dpi,
                options,
            );
            result.redaction = None;
            return result;
        }
        let rect = match options.crop_rect {
            Some(roi) => client_bounds(win, roi).unwrap(),
            None => win.client_rect,
        };
        let img = crop_to_bounds(raster, surface, rect).unwrap();
        self.frames.render(
            request,
            img,
            "fixture".into(),
            win.window_id,
            win.window_rect,
            win.client_rect,
            rect,
            win.dpi,
            options,
        )
    }
}

fn runtime(mode: Mode) -> (MouseRuntime<Fixture>, String, Arc<AtomicUsize>) {
    let scans = Arc::new(AtomicUsize::new(0));
    let rt = MouseRuntime::with_backend(
        Fixture {
            mode,
            scans: Arc::clone(&scans),
            frames: FrameCache::default(),
        },
        RuntimeConfig {
            enable_hotkey: false,
            enable_human_monitor: false,
            enable_overlay: false,
            disable_lean_kernel: true,
            ..Default::default()
        },
    );
    let cid = rt.create_cursor("a", None, None, None).unwrap().cursor_id;
    rt.acquire_window("a", window().window_id, Some(&cid)).unwrap();
    (rt, cid, scans)
}

fn shoot(rt: &MouseRuntime<Fixture>, cid: &str, options: CaptureOptions) -> CaptureResult {
    rt.screenshot(
        "a",
        Some(cid),
        Some(window().window_id),
        CaptureTarget::Client,
        options,
    )
    .unwrap()
}

fn black(img: &RgbaImage, x: i32, y: i32) -> bool {
    let i = ((y as u32 * img.width + x as u32) * 4) as usize;
    img.data[i..i + 3] == [0, 0, 0]
}

/// Desktop coordinate -> final image pixel for a capture of `cap` delivered as `w` x `h`.
fn to_image(cap: RectI32, w: u32, h: u32, x: i32, y: i32) -> (i32, i32) {
    (
        (x - cap.left) * w as i32 / cap.width(),
        (y - cap.top) * h as i32 / cap.height(),
    )
}

#[test]
fn masks_the_field_through_retina_crop_resize_and_grid() {
    let (rt, cid, scans) = runtime(Mode::Field);
    for (crop, max_width, grid) in [
        (None, None, false),
        (None, Some(380), true),
        (Some(RectI32::new(50, 50, 250, 150)), Some(300), true),
    ] {
        let shot = shoot(
            &rt,
            &cid,
            CaptureOptions {
                crop_rect: crop,
                max_width,
                grid,
                grid_step: 100,
                ..Default::default()
            },
        );
        assert!(matches!(shot.status, CaptureStatus::Captured { .. }));
        let report = shot.redaction.clone().expect("report");
        assert_eq!((report.source.as_str(), report.masked_regions), ("fixture", 1));
        let meta = shot.meta.clone().unwrap();
        let img = decode_png_to_rgba(&shot.png_bytes).unwrap();
        assert_eq!((img.width, img.height), (meta.image_size.width, meta.image_size.height));
        let cap = meta.capture_rect;
        let at = |x, y| to_image(cap, img.width, img.height, x, y);
        // Inside the field (away from grid lines at multiples of 100 and from labels).
        for (x, y) in [(1105, 603), (1150, 610), (1195, 617), (1120, 612)] {
            let (px, py) = at(x, y);
            if !grid || (px % 100 > 2 && py % 100 > 2) {
                assert!(black(&img, px, py), "expected mask at {x},{y} -> {px},{py}");
            }
        }
        // Well outside the padded field stays unmasked.
        for (x, y) in [(1090, 610), (1210, 610), (1150, 590), (1150, 630)] {
            let (px, py) = at(x, y);
            assert!(!black(&img, px, py), "unexpected mask at {x},{y}");
        }
    }
    assert_eq!(scans.load(Ordering::SeqCst), 3, "one scan per released frame");
}

#[test]
fn incremental_frames_only_ever_contain_masked_pixels() {
    let (rt, cid, _) = runtime(Mode::Field);
    let first = rt
        .screenshot_with_delivery(
            "a",
            Some(&cid),
            Some(window().window_id),
            CaptureTarget::Client,
            CaptureOptions::default(),
            DeliveryOptions::default(),
        )
        .unwrap()
        .0;
    let base = first.meta.unwrap().snapshot_id;
    let (second, transfer) = rt
        .screenshot_with_delivery(
            "a",
            Some(&cid),
            Some(window().window_id),
            CaptureTarget::Client,
            CaptureOptions::default(),
            DeliveryOptions {
                since_snapshot_id: Some(base.clone()),
                allow_patch: true,
                ..Default::default()
            },
        )
        .unwrap();
    // The cached base is the masked frame, so an identical masked frame is "unchanged".
    assert_eq!(transfer, FrameTransfer::Unchanged { base_snapshot_id: base });
    assert!(second.png_bytes.is_empty());
    assert_eq!(second.redaction.unwrap().masked_regions, 1);
}

#[test]
fn detector_failure_timeout_panic_and_bypass_withhold_the_image() {
    for mode in [Mode::Fail, Mode::Slow, Mode::Panic, Mode::Bypass] {
        let (rt, cid, scans) = runtime(mode);
        let started = Instant::now();
        let shot = shoot(&rt, &cid, CaptureOptions::default());
        let reason = match &shot.status {
            CaptureStatus::Unavailable { reason } => reason.clone(),
            other => panic!("image released in fail-closed case: {other:?}"),
        };
        assert!(reason.contains("Secure input fields"), "{reason}");
        assert!(shot.png_bytes.is_empty() && shot.meta.is_none() && shot.redaction.is_none());
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        assert!(
            started.elapsed() < SECURE_SCAN_BUDGET * 3,
            "the gate must not wait much longer than its budget"
        );
    }
}

#[test]
fn platforms_without_a_detector_keep_the_previous_behavior() {
    let (rt, cid, scans) = runtime(Mode::Unsupported);
    let shot = shoot(&rt, &cid, CaptureOptions::default());
    assert!(matches!(shot.status, CaptureStatus::Captured { .. }));
    assert!(shot.redaction.is_none());
    assert_eq!(scans.load(Ordering::SeqCst), 0);
    let img = decode_png_to_rgba(&shot.png_bytes).unwrap();
    let cap = shot.meta.unwrap().capture_rect;
    let (x, y) = to_image(cap, img.width, img.height, 1150, 610);
    assert!(!black(&img, x, y));
}
