use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use windows::core::{factory, Interface};
use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, IsIconic, IsWindow, WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR,
};

use crate::capture::{
    capture_hwnd_print_window, capture_target, create_d3d11_device, crop_rgba,
    finalize_capture_with_prev, fnv1a_64, readback_d3d11_texture, CaptureOptions, RgbaImage,
    WinRtGuard,
};
use crate::dpi::init_dpi_awareness;
use crate::uia::UiAutomationBackend;
use crate::window_discovery::u64_to_hwnd;

const DEFAULT_MAX_SESSIONS: usize = 8;
const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30);

struct LatestFrame {
    seq: u64,
    image: Option<RgbaImage>,
}

struct PooledWgcSession {
    hwnd: u64,
    driver_name: &'static str,
    window_size: (i32, i32),
    closed: Arc<AtomicBool>,
    item_closed: Arc<AtomicBool>,
    ever_received_frame: Arc<AtomicBool>,
    session: Option<GraphicsCaptureSession>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    item: Option<GraphicsCaptureItem>,
    token: EventRegistrationToken,
    latest: Arc<(Mutex<LatestFrame>, Condvar)>,
    last_used: Instant,
}

impl Drop for PooledWgcSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(pool) = self.frame_pool.as_ref() {
            let _ = pool.RemoveFrameArrived(self.token);
        }
        let alive = !self.item_closed.load(Ordering::SeqCst)
            && unsafe { IsWindow(u64_to_hwnd(self.hwnd)) }.as_bool();
        let had_frame = self.ever_received_frame.load(Ordering::Acquire);
        if alive && had_frame {
            if let Some(sess) = self.session.take() {
                let _ = sess.Close();
            }
            if let Some(pool) = self.frame_pool.take() {
                let _ = pool.Close();
            }
            let _ = self.item.take();
        } else {
            // Offload WinRT/DWM teardown to a detached reaper thread when the target
            // window is dead OR WGC never produced a frame (e.g. headless CI / WARP stall),
            // avoiding synchronous `Close()` hangs on the WGC pool worker thread.
            let sess = self.session.take();
            let pool = self.frame_pool.take();
            let item = self.item.take();
            if sess.is_some() || pool.is_some() || item.is_some() {
                let _ = thread::Builder::new()
                    .name("crunch-mouse-wgc-reap".into())
                    .spawn(move || {
                        if let Some(s) = sess {
                            let _ = s.Close();
                        }
                        if let Some(p) = pool {
                            let _ = p.Close();
                        }
                        drop(item);
                    });
            }
        }
    }
}

impl PooledWgcSession {
    fn create(hwnd: HWND, expected_size: (i32, i32)) -> Result<Self, String> {
        let (d3d_device, d3d_ctx, driver_name) = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("cast IDXGIDevice failed: {e}"))?;
        let winrt_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
        let winrt_device: IDirect3DDevice = winrt_inspectable
            .cast()
            .map_err(|e| format!("cast IDirect3DDevice failed: {e}"))?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| format!("CreateForWindow failed: {e}"))?;
        let size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err("WGC item has empty size".into());
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);

        let closed = Arc::new(AtomicBool::new(false));
        let item_closed = Arc::new(AtomicBool::new(false));
        let ever_received_frame = Arc::new(AtomicBool::new(false));
        let item_closed_cb = Arc::clone(&item_closed);
        let _ = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, _>::new(
            move |_, _| {
                item_closed_cb.store(true, Ordering::SeqCst);
                Ok(())
            },
        ));
        let closed_cb = Arc::clone(&closed);
        let ever_received_frame_cb = Arc::clone(&ever_received_frame);
        let latest = Arc::new((
            Mutex::new(LatestFrame {
                seq: 0,
                image: None,
            }),
            Condvar::new(),
        ));
        let latest_cb = Arc::clone(&latest);
        let device_cb = d3d_device.clone();
        let ctx_cb = d3d_ctx.clone();

        let token = frame_pool
            .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(
                move |pool, _| {
                    if closed_cb.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Some(pool) = pool.as_ref() {
                        if let Ok(frame) = pool.TryGetNextFrame() {
                            if let Ok(surface) = frame.Surface() {
                                if let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() {
                                    if let Ok(tex) =
                                        unsafe { access.GetInterface::<ID3D11Texture2D>() }
                                    {
                                        if let Ok(img) =
                                            readback_d3d11_texture(&device_cb, &ctx_cb, &tex)
                                        {
                                            ever_received_frame_cb.store(true, Ordering::Release);
                                            let (lock, cvar) = &*latest_cb;
                                            if let Ok(mut guard) = lock.lock() {
                                                guard.seq += 1;
                                                guard.image = Some(img);
                                                cvar.notify_all();
                                            }
                                        }
                                    }
                                }
                            }
                            let _ = frame.Close();
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived subscribe failed: {e}"))?;

        session
            .StartCapture()
            .map_err(|e| format!("StartCapture failed: {e}"))?;

        Ok(Self {
            hwnd: crate::window_discovery::hwnd_to_u64(hwnd),
            driver_name,
            window_size: expected_size,
            closed,
            item_closed,
            ever_received_frame,
            session: Some(session),
            frame_pool: Some(frame_pool),
            item: Some(item),
            token,
            latest,
            last_used: Instant::now(),
        })
    }

    fn grab_rgba(
        &mut self,
        wait_new_frame_ms: u64,
        cold_timeout_ms: u64,
    ) -> Result<RgbaImage, String> {
        self.last_used = Instant::now();
        let (lock, cvar) = &*self.latest;
        let mut guard = lock
            .lock()
            .map_err(|_| "WGC frame lock poisoned".to_string())?;

        if guard.image.is_none() {
            let (g, _) = cvar
                .wait_timeout_while(guard, Duration::from_millis(cold_timeout_ms), |f| {
                    f.image.is_none()
                })
                .map_err(|_| "WGC condvar wait failed".to_string())?;
            guard = g;
        } else if wait_new_frame_ms > 0 {
            let prev_seq = guard.seq;
            let (g, _) = cvar
                .wait_timeout_while(guard, Duration::from_millis(wait_new_frame_ms), |f| {
                    f.seq == prev_seq
                })
                .map_err(|_| "WGC condvar wait failed".to_string())?;
            guard = g;
        }

        guard
            .image
            .as_ref()
            .map(|img| RgbaImage {
                width: img.width,
                height: img.height,
                data: img.data.clone(),
            })
            .ok_or_else(|| "timed out waiting for pooled WGC frame".to_string())
    }
}

enum PoolCmd {
    Grab {
        window_id: WindowId,
        expected_size: (i32, i32),
        wait_new_frame_ms: u64,
        reply: mpsc::Sender<Result<(RgbaImage, String), String>>,
    },
    Invalidate {
        window_id: WindowId,
    },
    Shutdown,
}

/// Bounded per-window WGC session pool running on a dedicated WinRT MTA worker thread
/// for 1–30 FPS continuous capture (FR-009 / Phase 2).
///
/// Automatically invalidates sessions on window close, minimize, resize, or idle TTL expiry,
/// while preserving `WARP` + `PrintWindow(PW_RENDERFULLCONTENT)` fallback and explicit error statuses.
pub struct WgcSessionPool {
    tx: Mutex<mpsc::Sender<PoolCmd>>,
    active_count: Arc<AtomicUsize>,
    last_frames: Mutex<HashMap<WindowId, RgbaImage>>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Default for WgcSessionPool {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SESSIONS, DEFAULT_IDLE_TTL)
    }
}

impl WgcSessionPool {
    pub fn new(max_sessions: usize, idle_ttl: Duration) -> Self {
        let max_sessions = max_sessions.max(1);
        let (tx, rx) = mpsc::channel::<PoolCmd>();
        let active_count = Arc::new(AtomicUsize::new(0));
        let active_c = Arc::clone(&active_count);
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_done_c = Arc::clone(&worker_done);

        let handle = thread::Builder::new()
            .name("crunch-mouse-wgc-pool".into())
            .spawn(move || {
                struct WorkerDoneGuard(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for WorkerDoneGuard {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        if let Ok(mut done) = lock.lock() {
                            *done = true;
                            cvar.notify_all();
                        }
                    }
                }
                let _done_guard = WorkerDoneGuard(worker_done_c);
                run_wgc_worker(rx, max_sessions, idle_ttl, active_c);
            })
            .ok();

        Self {
            tx: Mutex::new(tx),
            active_count,
            last_frames: Mutex::new(HashMap::new()),
            worker_done,
            handle,
        }
    }

    pub fn active_session_count(&self) -> usize {
        self.active_count.load(Ordering::Relaxed)
    }

    pub fn invalidate(&self, window_id: WindowId) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(PoolCmd::Invalidate { window_id });
        }
        if let Ok(mut frames) = self.last_frames.lock() {
            frames.remove(&window_id);
        }
    }

    /// Captures a window/client/sub-rect/UI element using the pooled WGC session when possible,
    /// falling back to `PrintWindow(PW_RENDERFULLCONTENT)` on failure.
    pub fn capture(
        &self,
        window: Option<&WindowInfo>,
        target: &CaptureTarget,
        options: &CaptureOptions,
    ) -> CaptureResult {
        init_dpi_awareness();
        match target {
            CaptureTarget::Desktop | CaptureTarget::Monitor { .. } => {
                return capture_target(window, target, options);
            }
            _ => {}
        }

        let Some(win) = window else {
            return CaptureResult::failed(CaptureStatus::WindowNotFound);
        };

        let hwnd = u64_to_hwnd(win.hwnd);
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            self.invalidate(win.window_id);
            return CaptureResult::failed(CaptureStatus::WindowNotFound);
        }
        if unsafe { IsIconic(hwnd) }.as_bool() || win.minimized {
            self.invalidate(win.window_id);
            return CaptureResult::failed(CaptureStatus::Minimized);
        }
        let mut affinity = 0u32;
        if unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok()
            && (affinity == WDA_MONITOR.0 || affinity == WDA_EXCLUDEFROMCAPTURE.0)
        {
            self.invalidate(win.window_id);
            return CaptureResult::failed(CaptureStatus::ProtectedContent);
        }
        if win.window_rect.is_empty() {
            return CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "window has zero width or height".into(),
            });
        }

        if options.force_print_window {
            return capture_target(Some(win), target, options);
        }

        let (mut img, method) = match self.grab_raw_window_rgba(win, 0) {
            Ok((image, method)) => (image, method),
            Err(wgc_err) => match capture_hwnd_print_window(hwnd, win.window_rect) {
                Ok(image) => (
                    image,
                    format!("print_window_fallback (wgc_pool: {wgc_err})"),
                ),
                Err(pw_err) => {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: format!(
                            "WGC pool failed ({wgc_err}); PrintWindow failed ({pw_err})"
                        ),
                    });
                }
            },
        };

        let desired_abs_rect = if let Some(crop) = options.crop_rect {
            RectI32::new(
                win.client_rect.left + crop.left,
                win.client_rect.top + crop.top,
                win.client_rect.left + crop.right,
                win.client_rect.top + crop.bottom,
            )
        } else {
            match target {
                CaptureTarget::Window => win.window_rect,
                CaptureTarget::Client => {
                    if win.client_rect.is_empty() {
                        win.window_rect
                    } else {
                        win.client_rect
                    }
                }
                CaptureTarget::SubRect { rect } => RectI32::new(
                    win.client_rect.left + rect.left,
                    win.client_rect.top + rect.top,
                    win.client_rect.left + rect.right,
                    win.client_rect.top + rect.bottom,
                ),
                CaptureTarget::UiElement { element_id } => {
                    match UiAutomationBackend::get_element_rect(win, element_id) {
                        Ok(r) if !r.is_empty() => r,
                        Ok(_) => {
                            return CaptureResult::failed(CaptureStatus::Unavailable {
                                reason: format!(
                                    "UI element '{element_id}' has empty bounding rect"
                                ),
                            });
                        }
                        Err(e) => {
                            return CaptureResult::failed(CaptureStatus::Unavailable {
                                reason: format!("failed to locate UI element '{element_id}': {e}"),
                            });
                        }
                    }
                }
                CaptureTarget::Desktop | CaptureTarget::Monitor { .. } => unreachable!(),
            }
        };

        let capture_rect = if desired_abs_rect != win.window_rect {
            let crop_x = (desired_abs_rect.left - win.window_rect.left).max(0) as u32;
            let crop_y = (desired_abs_rect.top - win.window_rect.top).max(0) as u32;
            let crop_w = desired_abs_rect.width().max(1) as u32;
            let crop_h = desired_abs_rect.height().max(1) as u32;
            if let Some(cropped) = crop_rgba(&img, crop_x, crop_y, crop_w, crop_h) {
                img = cropped;
                RectI32::new(
                    win.window_rect.left + crop_x as i32,
                    win.window_rect.top + crop_y as i32,
                    win.window_rect.left + crop_x as i32 + img.width as i32,
                    win.window_rect.top + crop_y as i32 + img.height as i32,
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

        if let Ok(mut frames) = self.last_frames.lock() {
            if frames.len() >= 16 && !frames.contains_key(&win.window_id) {
                frames.clear();
            }
            frames.insert(win.window_id, clean_img);
        }

        result
    }

    /// Captures a raw RGBA8 buffer of a window or client-relative ROI without encoding (FR-012 / Phase 4).
    pub fn capture_raw_rgba(
        &self,
        win: &WindowInfo,
        client_roi: Option<RectI32>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let hwnd = u64_to_hwnd(win.hwnd);
        if hwnd.0.is_null()
            || !unsafe { IsWindow(hwnd) }.as_bool()
            || unsafe { IsIconic(hwnd) }.as_bool()
            || win.window_rect.is_empty()
        {
            return None;
        }
        let img = capture_hwnd_print_window(hwnd, win.window_rect)
            .or_else(|_| self.grab_raw_window_rgba(win, 25).map(|(i, _)| i))
            .ok()?;
        let cropped = if let Some(roi) = client_roi {
            let abs_left = win.client_rect.left + roi.left;
            let abs_top = win.client_rect.top + roi.top;
            let cx = (abs_left - win.window_rect.left).max(0) as u32;
            let cy = (abs_top - win.window_rect.top).max(0) as u32;
            let cw = roi.width().max(1) as u32;
            let ch = roi.height().max(1) as u32;
            crop_rgba(&img, cx, cy, cw, ch).unwrap_or(img)
        } else {
            img
        };
        Some((cropped.width, cropped.height, cropped.data))
    }

    /// Fast raw pixel digest over a window or client-relative ROI without PNG encoding (FR-012).
    pub fn capture_roi_digest(&self, win: &WindowInfo, client_roi: Option<RectI32>) -> Option<u64> {
        self.capture_raw_rgba(win, client_roi)
            .map(|(_, _, data)| fnv1a_64(&data))
    }

    fn grab_raw_window_rgba(
        &self,
        win: &WindowInfo,
        wait_new_frame_ms: u64,
    ) -> Result<(RgbaImage, String), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| "WGC pool channel lock poisoned".to_string())?;
            tx.send(PoolCmd::Grab {
                window_id: win.window_id,
                expected_size: (win.window_rect.width(), win.window_rect.height()),
                wait_new_frame_ms,
                reply: reply_tx,
            })
            .map_err(|_| "WGC pool worker shut down".to_string())?;
        }
        reply_rx
            .recv_timeout(Duration::from_millis(1200))
            .map_err(|_| "WGC pool worker timed out".to_string())?
    }
}

impl Drop for WgcSessionPool {
    fn drop(&mut self) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(PoolCmd::Shutdown);
        }
        if let Some(h) = self.handle.take() {
            let (lock, cvar) = &*self.worker_done;
            let finished = lock
                .lock()
                .ok()
                .and_then(|g| {
                    cvar.wait_timeout_while(g, Duration::from_secs(2), |done| !*done)
                        .ok()
                })
                .is_some_and(|(g, _)| *g);
            if finished {
                let _ = h.join();
            }
            // If WinRT/DWM refuses to return during shutdown, detach instead of hanging forever.
        }
    }
}

fn run_wgc_worker(
    rx: mpsc::Receiver<PoolCmd>,
    max_sessions: usize,
    idle_ttl: Duration,
    active_count: Arc<AtomicUsize>,
) {
    // Keep WinRT MTA initialized for the entire lifetime of all pooled sessions!
    let _rt_guard = match WinRtGuard::init() {
        Ok(g) => g,
        Err(_) => return,
    };
    let mut sessions: HashMap<WindowId, PooledWgcSession> = HashMap::new();

    loop {
        let cmd = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        // Periodic idle & closed-window eviction.
        let now = Instant::now();
        sessions.retain(|wid, sess| {
            let alive = unsafe { IsWindow(u64_to_hwnd(wid.hwnd)) }.as_bool();
            let not_min = !unsafe { IsIconic(u64_to_hwnd(wid.hwnd)) }.as_bool();
            alive && not_min && now.duration_since(sess.last_used) <= idle_ttl
        });

        match cmd {
            Some(PoolCmd::Shutdown) => break,
            Some(PoolCmd::Invalidate { window_id }) => {
                sessions.remove(&window_id);
            }
            Some(PoolCmd::Grab {
                window_id,
                expected_size,
                wait_new_frame_ms,
                reply,
            }) => {
                if sessions
                    .get(&window_id)
                    .is_some_and(|s| s.window_size != expected_size)
                {
                    sessions.remove(&window_id);
                }

                let is_warm = sessions.contains_key(&window_id);
                if !is_warm {
                    if sessions.len() >= max_sessions {
                        if let Some(oldest_key) = sessions
                            .iter()
                            .min_by_key(|(_, s)| s.last_used)
                            .map(|(k, _)| *k)
                        {
                            sessions.remove(&oldest_key);
                        }
                    }
                    match PooledWgcSession::create(u64_to_hwnd(window_id.hwnd), expected_size) {
                        Ok(sess) => {
                            sessions.insert(window_id, sess);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            active_count.store(sessions.len(), Ordering::Relaxed);
                            continue;
                        }
                    }
                }

                let res = if let Some(sess) = sessions.get_mut(&window_id) {
                    let driver = sess.driver_name;
                    match sess.grab_rgba(wait_new_frame_ms, 800) {
                        Ok(img) => {
                            let tag = if is_warm {
                                format!("wgc_{driver}_pooled")
                            } else {
                                format!("wgc_{driver}_cold")
                            };
                            Ok((img, tag))
                        }
                        Err(err) => {
                            sessions.remove(&window_id);
                            Err(err)
                        }
                    }
                } else {
                    Err("missing pooled WGC session".to_string())
                };
                let _ = reply.send(res);
            }
            None => {}
        }

        active_count.store(sessions.len(), Ordering::Relaxed);
    }

    // Explicitly drop all WinRT sessions BEFORE `_rt_guard` calls `RoUninitialize()`.
    sessions.clear();
    active_count.store(0, Ordering::Relaxed);
}
