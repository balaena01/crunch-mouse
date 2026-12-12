use super::*;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

fn window(id: u32, owner: &str) -> WindowInfo {
    crate::window_info_from_record(
        &crate::MacWindowRecord {
            cg_window_id: id,
            pid: 17,
            process_start_time_100ns: 123,
            owner_name: "fixture".into(),
            window_name: "view".into(),
            layer: 0,
            bounds: RectI32::new(-60, 0, -58, 2),
            on_screen: true,
            is_elevated: Some(false),
        },
        Some(owner.into()),
    )
}

fn pixels(value: u8) -> RgbaImage {
    RgbaImage {
        width: 4,
        height: 4,
        data: vec![value; 64],
    }
}

#[derive(Default)]
struct Script {
    opened: AtomicUsize,
    cancelled: AtomicUsize,
    timeout: AtomicBool,
    waits: Mutex<Vec<u32>>,
}

impl Script {
    fn open(self: &Arc<Self>) -> Option<Fake> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        Some(Fake(self.clone()))
    }
}

struct Fake(Arc<Script>);

impl Session for Fake {
    fn next(&self, wait: u32) -> Option<RgbaImage> {
        let mut waits = self.0.waits.lock().unwrap();
        waits.push(wait);
        (!self.0.timeout.load(Ordering::SeqCst)).then(|| pixels(waits.len() as u8))
    }

    fn cancel(&self) {
        self.0.cancelled.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn warm_session_requires_a_new_frame_and_respects_owner_geometry_and_capacity() {
    let pool = StreamPool::new(Duration::from_secs(2)).unwrap();
    let script = Arc::new(Script::default());
    let read = |win: &WindowInfo| pool.read(win, &|| true, |_| script.open());
    let mut first = window(7, "a");
    for expected in [1, 2] {
        let Read::Frame(frame) = read(&first) else {
            panic!("missing frame")
        };
        assert_eq!(frame.data[0], expected);
    }
    assert_eq!(script.opened.load(Ordering::SeqCst), 1);
    assert_eq!(*script.waits.lock().unwrap(), [COLD_WAIT_MS, WARM_WAIT_MS]);
    first.window_rect.right += 1;
    assert!(matches!(read(&first), Read::Frame(_)));
    first.owner_agent = Some("b".into());
    assert!(matches!(read(&first), Read::Frame(_)));
    assert_eq!(script.opened.load(Ordering::SeqCst), 3);
    assert_eq!(script.cancelled.load(Ordering::SeqCst), 2);
    assert!(matches!(read(&window(8, "a")), Read::Frame(_)));
    assert!(matches!(read(&window(9, "c")), Read::OneShot));
    pool.stop(Some("a"));
    assert_eq!(pool.active(), 1);
    pool.invalidate(first.window_id);
    assert_eq!(pool.active(), 0);
}

#[test]
fn timeout_uses_only_authorized_one_shot_and_does_not_reopen_during_cooldown() {
    let pool = StreamPool::new(Duration::from_secs(2)).unwrap();
    let script = Arc::new(Script::default());
    script.timeout.store(true, Ordering::SeqCst);
    let legacy = Cell::new(0);
    let win = window(1, "a");
    let capture = || {
        legacy.set(legacy.get() + 1);
        Ok(pixels(17))
    };
    for _ in 0..2 {
        let (frame, method) = read_window(
            Some(&pool),
            &win,
            &|| true,
            || true,
            |_| script.open(),
            capture,
        )
        .unwrap();
        assert_eq!(method, "macos_screencapture");
        assert_eq!(frame.data[0], 17);
    }
    assert_eq!(legacy.get(), 2);
    assert_eq!(script.opened.load(Ordering::SeqCst), 1);
    assert_eq!(script.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(pool.active(), 0);
    assert!(read_window(
        Some(&pool),
        &win,
        &|| false,
        || true,
        |_| script.open(),
        capture
    )
    .is_err());
    let seen = Cell::new(false);
    assert!(read_window(
        Some(&pool),
        &win,
        &|| true,
        || !seen.replace(true),
        |_| script.open(),
        capture
    )
    .is_err());
    assert_eq!(legacy.get(), 2);
}

#[test]
fn unavailable_framework_falls_back_only_while_authorized() {
    let pool = StreamPool::<Fake>::new(Duration::from_secs(2)).unwrap();
    let win = window(1, "a");
    let attempts = Cell::new(0);
    let legacy = Cell::new(0);
    let open = |_: &WindowInfo| {
        attempts.set(attempts.get() + 1);
        None
    };
    let capture = || {
        legacy.set(legacy.get() + 1);
        Ok(pixels(5))
    };
    for available in [None, Some(&pool), Some(&pool)] {
        let (_, method) = read_window(available, &win, &|| true, || true, open, capture).unwrap();
        assert_eq!(method, "macos_screencapture");
    }
    assert_eq!(attempts.get(), 1);
    assert_eq!(legacy.get(), 3);
    assert_eq!(pool.active(), 0);
    assert!(read_window(Some(&pool), &win, &|| false, || true, open, capture).is_err());
    assert_eq!(legacy.get(), 3);
}

#[test]
fn never_publish_a_frame_after_replacement_or_lost_permission() {
    let pool = StreamPool::new(Duration::from_secs(2)).unwrap();
    let first = window(1, "a");
    let script = Arc::new(Script::default());
    let seen = Cell::new(false);
    let frame = read_window(
        Some(&pool),
        &first,
        &|| true,
        || !seen.replace(true),
        |_| script.open(),
        || panic!("no fallback"),
    );
    assert!(frame.is_err());
    assert_eq!(pool.active(), 0);
    let mut stale = first.clone();
    stale.window_id.process_start_time_100ns += 1;
    assert!(matches!(
        pool.read(&stale, &|| true, |_| panic!()),
        Read::Cancelled
    ));
    assert_eq!(script.opened.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupt_wakes_a_blocked_read_without_fallback_or_late_publication() {
    struct Blocked(mpsc::Sender<()>, Mutex<bool>, Condvar);
    impl Session for Blocked {
        fn next(&self, _: u32) -> Option<RgbaImage> {
            let cancelled = self.1.lock().unwrap();
            self.0.send(()).unwrap();
            let (flag, _) = self
                .2
                .wait_timeout_while(cancelled, Duration::from_secs(2), |v| !*v)
                .unwrap();
            assert!(*flag);
            Some(pixels(99))
        }
        fn cancel(&self) {
            *self.1.lock().unwrap() = true;
            self.2.notify_all();
        }
    }
    let pool = StreamPool::new(Duration::from_secs(4)).unwrap();
    let (sender, started) = mpsc::channel();
    thread::scope(|scope| {
        let read = scope.spawn(|| {
            read_window(
                Some(&pool),
                &window(1, "a"),
                &|| true,
                || true,
                |_| Some(Blocked(sender, Mutex::new(false), Condvar::new())),
                || panic!("no fallback"),
            )
        });
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        pool.stop(None);
        assert!(read.join().unwrap().is_err());
    });
    assert_eq!(pool.active(), 0);
}

#[test]
fn inactive_stream_stops_without_another_screenshot() {
    let pool = StreamPool::new(Duration::from_millis(40)).unwrap();
    let script = Arc::new(Script::default());
    assert!(matches!(
        pool.read(&window(1, "a"), &|| true, |_| script.open()),
        Read::Frame(_)
    ));
    let deadline = Instant::now() + Duration::from_secs(1);
    while pool.active() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(script.cancelled.load(Ordering::SeqCst), 1);
}

#[test]
fn bgra_stride_alpha_and_size_checks() {
    let buffer = [
        3, 2, 1, 255, 11, 22, 33, 44, 10, 32, 64, 128, 55, 66, 77, 88,
    ];
    assert_eq!(
        from_bgra(&buffer, 1, 2, 8).unwrap().data,
        [1, 2, 3, 255, 128, 64, 20, 128]
    );
    assert_eq!(from_bgra(&[10, 20, 30, 0], 1, 1, 4).unwrap().data, [0; 4]);
    assert!(from_bgra(&buffer, 1, 2, 3).is_none());
    assert!(from_bgra(&buffer[..15], 1, 2, 8).is_none());
    assert!(from_bgra(&buffer, 1, 2, usize::MAX).is_none());
    assert!(from_bgra(&buffer, u32::MAX, u32::MAX, 4).is_none());
}
