//! Per-window ScreenCaptureKit policy. The native adapter has no role in authorization.
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crunch_mouse_core::{RectI32, WindowId, WindowInfo};
use crunch_mouse_runtime::RgbaImage;

const MAX_STREAMS: usize = 2;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const COLD_WAIT_MS: u32 = 750;
const WARM_WAIT_MS: u32 = 140;

#[cfg(test)]
#[path = "../tests/fixtures/window_stream.rs"]
mod tests;

pub(super) trait Session: Send + Sync + 'static {
    /// Only complete frames produced for this read may be returned.
    fn next(&self, timeout_ms: u32) -> Option<RgbaImage>;
    /// Wake readers and request asynchronous shutdown. Never wait for the OS here.
    fn cancel(&self);
}

pub(super) enum Read {
    Frame(RgbaImage),
    OneShot,
    Cancelled,
}

struct Slot<S> {
    owner: String,
    rect: RectI32,
    dpi: u32,
    stream: Option<Arc<S>>,
    deadline: Instant,
}

impl<S: Session> Slot<S> {
    fn stop(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.cancel();
        }
    }
}

struct State<S> {
    slots: HashMap<WindowId, Slot<S>>,
    shutdown: bool,
}

struct Shared<S> {
    state: Mutex<State<S>>,
    wake: Condvar,
}

pub(super) struct StreamPool<S: Session> {
    shared: Arc<Shared<S>>,
    worker: Option<JoinHandle<()>>,
    idle: Duration,
}

impl<S: Session> StreamPool<S> {
    pub fn new(idle: Duration) -> Option<Self> {
        let shared = Arc::new(Shared::<S> {
            state: Mutex::new(State {
                slots: HashMap::new(),
                shutdown: false,
            }),
            wake: Condvar::new(),
        });
        let background = Arc::clone(&shared);
        // Stopping must not depend on another capture request arriving.
        let worker = thread::Builder::new()
            .name("mouse-sck-idle".into())
            .spawn(move || {
                let mut state = background.state.lock().unwrap();
                while !state.shutdown {
                    let now = Instant::now();
                    state.slots.retain(|_, slot| {
                        if now >= slot.deadline {
                            slot.stop();
                            return false;
                        }
                        true
                    });
                    state = match state.slots.values().map(|slot| slot.deadline).min() {
                        Some(deadline) => {
                            background
                                .wake
                                .wait_timeout(
                                    state,
                                    deadline.saturating_duration_since(Instant::now()),
                                )
                                .unwrap()
                                .0
                        }
                        None => background.wake.wait(state).unwrap(),
                    };
                }
            })
            .ok()?;
        Some(Self {
            shared,
            worker: Some(worker),
            idle,
        })
    }

    pub fn active(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap()
            .slots
            .values()
            .filter(|slot| slot.stream.is_some())
            .count()
    }

    pub fn invalidate(&self, id: WindowId) {
        if let Some(mut slot) = self.shared.state.lock().unwrap().slots.remove(&id) {
            slot.stop();
        }
        self.shared.wake.notify_all();
    }

    pub fn stop(&self, agent: Option<&str>) {
        self.shared.state.lock().unwrap().slots.retain(|_, slot| {
            if agent.is_none_or(|id| id == slot.owner) {
                slot.stop();
                return false;
            }
            true
        });
        self.shared.wake.notify_all();
    }

    pub fn read(
        &self,
        win: &WindowInfo,
        lease: &dyn Fn() -> bool,
        create: impl FnOnce(&WindowInfo) -> Option<S>,
    ) -> Read {
        let id = win.window_id;
        let Some(owner) = win.owner_agent.as_deref().filter(|s| !s.is_empty()) else {
            return Read::Cancelled;
        };
        if !lease()
            || win.minimized
            || !win.visible
            || win.window_rect.is_empty()
            || id.pid == 0
            || id.process_start_time_100ns == 0
            || id.native_id() == 0
            || id.native_id() > u64::from(u32::MAX)
            || id.pid != win.pid
            || id.native_id() != win.hwnd
            || id.process_start_time_100ns != win.process_start_time_100ns
        {
            self.invalidate(id);
            return Read::Cancelled;
        }
        let (session, timeout) = {
            let mut state = self.shared.state.lock().unwrap();
            let now = Instant::now();
            if let Some(slot) = state.slots.get_mut(&id) {
                if slot.owner != owner
                    || slot.rect != win.window_rect
                    || slot.dpi != win.dpi
                    || slot.deadline <= now
                {
                    slot.stop();
                    state.slots.remove(&id);
                }
            }
            let warm = state.slots.contains_key(&id);
            if !warm && state.slots.len() >= MAX_STREAMS {
                return Read::OneShot;
            }
            // Creation only allocates an inert handle. The first read starts the stream
            // after it is visible to the stop path and the lease has been checked again.
            let slot = state.slots.entry(id).or_insert_with(|| Slot {
                owner: owner.to_string(),
                rect: win.window_rect,
                dpi: win.dpi,
                stream: create(win).map(Arc::new),
                deadline: now + self.idle,
            });
            self.shared.wake.notify_one();
            let Some(session) = slot.stream.as_ref() else {
                // Bounded cooldown after an unavailable framework or timed-out stream.
                return Read::OneShot;
            };
            slot.deadline = now + self.idle;
            (
                Arc::clone(session),
                if warm { WARM_WAIT_MS } else { COLD_WAIT_MS },
            )
        };
        if !lease() {
            self.invalidate(id);
            return Read::Cancelled;
        }
        let image = session.next(timeout);
        let allowed = lease();
        let mut state = self.shared.state.lock().unwrap();
        let Some(slot) = state.slots.get_mut(&id) else {
            return Read::Cancelled;
        };
        if !slot
            .stream
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &session))
        {
            return Read::Cancelled;
        }
        if !allowed {
            slot.stop();
            state.slots.remove(&id);
            return Read::Cancelled;
        }
        slot.deadline = Instant::now() + self.idle;
        if let Some(frame) =
            image.filter(|frame| frame.valid() && frame.data.len() <= MAX_FRAME_BYTES)
        {
            Read::Frame(frame)
        } else {
            slot.stop();
            Read::OneShot
        }
    }
}

impl<S: Session> Drop for StreamPool<S> {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().shutdown = true;
        self.stop(None);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Only the original window is eligible for a fallback. A rejected lease, close or
/// identity change invalidates any stream and discards even an otherwise valid frame.
pub(super) fn read_window<S: Session>(
    pool: Option<&StreamPool<S>>,
    win: &WindowInfo,
    lease: &dyn Fn() -> bool,
    same_target: impl Fn() -> bool,
    open: impl FnOnce(&WindowInfo) -> Option<S>,
    one_shot: impl FnOnce() -> Result<RgbaImage, String>,
) -> Result<(RgbaImage, &'static str), String> {
    let cancelled = || {
        if let Some(pool) = pool {
            pool.invalidate(win.window_id);
        }
        "Window capture cancelled. No frame returned. / 窓の取得を中止し、画像を返しませんでした。"
            .to_string()
    };
    let valid = || lease() && same_target();
    if !valid() {
        return Err(cancelled());
    }
    let read = pool.map_or(Read::OneShot, |pool| pool.read(win, lease, open));
    let result = match read {
        Read::Frame(frame) => (frame, "macos_sck"),
        Read::OneShot if valid() => (one_shot()?, "macos_screencapture"),
        Read::Cancelled | Read::OneShot => return Err(cancelled()),
    };
    if !valid() {
        return Err(cancelled());
    }
    Ok(result)
}

/// Convert a locked 32BGRA buffer to straight-alpha RGBA without copying row padding.
pub(super) fn from_bgra(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Option<RgbaImage> {
    let row = (width as usize).checked_mul(4)?;
    let len = row.checked_mul(height as usize)?;
    if len == 0
        || len > MAX_FRAME_BYTES
        || stride < row
        || stride.checked_mul(height as usize)? > pixels.len()
    {
        return None;
    }
    let mut data = Vec::with_capacity(len);
    for line in pixels.chunks_exact(stride).take(height as usize) {
        for p in line[..row].chunks(4) {
            let alpha = p[3];
            if alpha == 255 {
                data.extend_from_slice(&[p[2], p[1], p[0], alpha]);
            } else if alpha == 0 {
                data.extend_from_slice(&[0; 4]);
            } else {
                let a = u16::from(alpha);
                let straight = |v| ((u16::from(v) * 255 + a / 2) / a).min(255) as u8;
                data.extend_from_slice(&[straight(p[2]), straight(p[1]), straight(p[0]), alpha]);
            }
        }
    }
    Some(RgbaImage {
        width,
        height,
        data,
    })
}
