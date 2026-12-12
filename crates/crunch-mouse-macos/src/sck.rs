//! Synchronous Rust boundary for the optional asynchronous, window-only SCStream bridge.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::ffi::c_void;
use std::ptr::NonNull;

use crunch_mouse_core::WindowInfo;
use crunch_mouse_runtime::RgbaImage;

use crate::stream::{from_bgra, Session};

#[repr(C)]
#[derive(Default)]
struct LockedFrame {
    buffer: *mut c_void,
    bytes: *const u8,
    len: usize,
    stride: usize,
    width: u32,
    height: u32,
}

unsafe extern "C" {
    fn cm_sck_new(id: u32, pid: i32, x: i32, y: i32, w: i32, h: i32) -> *mut c_void;
    fn cm_sck_read(stream: *mut c_void, timeout_ms: u32, frame: *mut LockedFrame) -> i32;
    fn cm_sck_unlock(frame: *mut LockedFrame);
    fn cm_sck_stop(stream: *mut c_void);
    fn cm_sck_free(stream: *mut c_void);
}

impl Drop for LockedFrame {
    fn drop(&mut self) {
        if !self.buffer.is_null() {
            // SAFETY: a successful read transfers a retained, read-locked buffer exactly once.
            unsafe { cm_sck_unlock(self) };
        }
    }
}

pub(super) struct NativeStream(NonNull<c_void>);

// SAFETY: the ARC object is retained until Drop. Its condition lock serializes the state,
// rejects a second concurrent read and allows cancellation from any thread.
unsafe impl Send for NativeStream {}
unsafe impl Sync for NativeStream {}

impl NativeStream {
    pub fn create(window: &WindowInfo) -> Option<Self> {
        let id = u32::try_from(window.native_id()).ok()?;
        let pid = i32::try_from(window.pid).ok()?;
        let r = window.window_rect;
        let width = r.right.checked_sub(r.left)?;
        let height = r.bottom.checked_sub(r.top)?;
        // SAFETY: scalar parameters only. The bridge creates an inert retained object or NULL.
        NonNull::new(unsafe { cm_sck_new(id, pid, r.left, r.top, width, height) }).map(Self)
    }
}

impl Session for NativeStream {
    fn next(&self, timeout_ms: u32) -> Option<RgbaImage> {
        let mut frame = LockedFrame::default();
        // SAFETY: the out parameter is not retained. The native delegate never calls Rust.
        let ok = unsafe { cm_sck_read(self.0.as_ptr(), timeout_ms, &mut frame) };
        if ok != 1
            || frame.buffer.is_null()
            || frame.bytes.is_null()
            || frame.len == 0
            || frame.len > 128 * 1024 * 1024
        {
            return None;
        }
        // SAFETY: the pixel buffer stays locked and retained until frame is dropped below.
        let pixels = unsafe { std::slice::from_raw_parts(frame.bytes, frame.len) };
        from_bgra(pixels, frame.width, frame.height, frame.stride)
    }

    fn cancel(&self) {
        // SAFETY: stop is idempotent and does not consume the handle.
        unsafe { cm_sck_stop(self.0.as_ptr()) };
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        // SAFETY: the last owner releases the single retain from cm_sck_new.
        unsafe { cm_sck_free(self.0.as_ptr()) };
    }
}
