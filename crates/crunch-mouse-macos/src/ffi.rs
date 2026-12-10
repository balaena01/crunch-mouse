#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;

use crunch_mouse_core::RectI32;

pub type CFTypeRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFIndex = isize;
pub type CFTypeID = usize;
pub type CFStringEncoding = u32;
pub type CFNumberType = isize;

pub type CGWindowID = u32;
pub type CGWindowListOption = u32;
pub type CGDirectDisplayID = u32;
pub type CGError = i32;
pub type CGEventSourceStateID = i32;
pub type CGEventType = u32;

pub type AXUIElementRef = CFTypeRef;
pub type AXValueRef = CFTypeRef;
pub type AXError = i32;
pub type AXValueType = u32;

pub const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
pub const K_CF_NUMBER_SINT64_TYPE: CFNumberType = 4;

pub const K_CG_WINDOW_LIST_OPTION_ALL: CGWindowListOption = 0;
pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: CGWindowListOption = 1 << 0;
pub const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: CGWindowListOption = 1 << 4;
pub const K_CG_NULL_WINDOW_ID: CGWindowID = 0;

pub const K_CG_ERROR_SUCCESS: CGError = 0;
pub const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: CGEventSourceStateID = 0;
pub const K_CG_ANY_INPUT_EVENT_TYPE: CGEventType = !0u32;

pub const K_AX_ERROR_SUCCESS: AXError = 0;
pub const K_AX_VALUE_TYPE_CGPOINT: AXValueType = 1;
pub const K_AX_VALUE_TYPE_CGSIZE: AXValueType = 2;

pub const PROC_PIDTBSDINFO: c_int = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

/// Exact macOS `<sys/proc_info.h>` `struct proc_bsdinfo` layout (136 bytes on arm64 & x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct ProcBsdInfo {
    pub pbi_flags: u32,
    pub pbi_status: u32,
    pub pbi_xstatus: u32,
    pub pbi_pid: u32,
    pub pbi_ppid: u32,
    pub pbi_uid: u32,
    pub pbi_gid: u32,
    pub pbi_ruid: u32,
    pub pbi_rgid: u32,
    pub pbi_svuid: u32,
    pub pbi_svgid: u32,
    pub rfu_1: u32,
    pub pbi_comm: [c_char; 16],
    pub pbi_name: [c_char; 32],
    pub pbi_nfiles: u32,
    pub pbi_pgid: u32,
    pub pbi_pjobc: u32,
    pub e_tdev: u32,
    pub e_tpgid: u32,
    pub pbi_nice: i32,
    pub pbi_start_tvsec: u64,
    pub pbi_start_tvusec: u64,
}

impl Default for ProcBsdInfo {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for this plain C struct.
        unsafe { std::mem::zeroed() }
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    pub fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
    pub fn CFArrayGetTypeID() -> CFTypeID;
    pub fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    pub fn CFDictionaryGetTypeID() -> CFTypeID;
    pub fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: CFStringEncoding,
        is_external_representation: u8,
    ) -> CFStringRef;
    pub fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(
        length: CFIndex,
        encoding: CFStringEncoding,
    ) -> CFIndex;
    pub fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: CFIndex,
        encoding: CFStringEncoding,
    ) -> u8;
    pub fn CFStringGetTypeID() -> CFTypeID;
    pub fn CFNumberGetValue(
        number: CFNumberRef,
        the_type: CFNumberType,
        value_ptr: *mut c_void,
    ) -> u8;
    pub fn CFNumberGetTypeID() -> CFTypeID;
    pub fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    pub fn CFBooleanGetTypeID() -> CFTypeID;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    pub fn CGWindowListCopyWindowInfo(
        option: CGWindowListOption,
        relative_to_window: CGWindowID,
    ) -> CFArrayRef;
    pub fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> u8;
    pub fn CGPreflightScreenCaptureAccess() -> u8;
    pub fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> CGError;
    pub fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    pub fn CGMainDisplayID() -> CGDirectDisplayID;
    pub fn CGEventSourceSecondsSinceLastEventType(
        state_id: CGEventSourceStateID,
        event_type: CGEventType,
    ) -> f64;
    pub fn CGEventCreate(source: *const c_void) -> CFTypeRef;
    pub fn CGEventGetLocation(event: CFTypeRef) -> CGPoint;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXIsProcessTrusted() -> u8;
    pub fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    pub fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementCopyActionNames(
        element: AXUIElementRef,
        names: *mut CFArrayRef,
    ) -> AXError;
    pub fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    pub fn AXUIElementGetTypeID() -> CFTypeID;
    pub fn AXValueGetTypeID() -> CFTypeID;
    pub fn AXValueGetValue(
        value: AXValueRef,
        the_type: AXValueType,
        value_ptr: *mut c_void,
    ) -> u8;
}

extern "C" {
    pub fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
}

/// RAII wrapper for owned CoreFoundation references (`Create` / `Copy` rule).
pub struct CfOwned(CFTypeRef);

impl CfOwned {
    pub fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    pub fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

pub fn cf_string(s: &str) -> Option<CfOwned> {
    let raw = unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            s.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfOwned::from_owned(raw)
}

pub fn cf_string_to_rust(cf_str: CFStringRef) -> Option<String> {
    if cf_str.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(cf_str) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(cf_str);
        if len <= 0 {
            return Some(String::new());
        }
        let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        if max_size <= 0 {
            return None;
        }
        let mut buf = vec![0u8; max_size as usize];
        let ok = CFStringGetCString(
            cf_str,
            buf.as_mut_ptr().cast::<c_char>(),
            max_size,
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        let cstr = CStr::from_ptr(buf.as_ptr().cast::<c_char>());
        Some(cstr.to_string_lossy().into_owned())
    }
}

pub fn cf_dict_get(dict: CFDictionaryRef, key: &str) -> CFTypeRef {
    if dict.is_null() {
        return ptr::null();
    }
    let Some(cf_key) = cf_string(key) else {
        return ptr::null();
    };
    unsafe { CFDictionaryGetValue(dict, cf_key.as_ptr()) }
}

pub fn cf_dict_get_string(dict: CFDictionaryRef, key: &str) -> Option<String> {
    cf_string_to_rust(cf_dict_get(dict, key))
}

pub fn cf_dict_get_i64(dict: CFDictionaryRef, key: &str) -> Option<i64> {
    let val = cf_dict_get(dict, key);
    if val.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out = 0i64;
        let ok = CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast());
        if ok != 0 {
            Some(out)
        } else {
            None
        }
    }
}

pub fn cf_dict_get_bool(dict: CFDictionaryRef, key: &str) -> Option<bool> {
    let val = cf_dict_get(dict, key);
    if val.is_null() {
        return None;
    }
    unsafe {
        let tid = CFGetTypeID(val);
        if tid == CFBooleanGetTypeID() {
            Some(CFBooleanGetValue(val) != 0)
        } else if tid == CFNumberGetTypeID() {
            let mut out = 0i64;
            let ok = CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast());
            if ok != 0 {
                Some(out != 0)
            } else {
                None
            }
        } else {
            None
        }
    }
}

pub fn cf_dict_get_rect(dict: CFDictionaryRef, key: &str) -> Option<RectI32> {
    let val = cf_dict_get(dict, key);
    if val.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(val) != CFDictionaryGetTypeID() {
            return None;
        }
        let mut cg = CGRect::default();
        if CGRectMakeWithDictionaryRepresentation(val, &mut cg) == 0 {
            return None;
        }
        let left = cg.origin.x.round() as i32;
        let top = cg.origin.y.round() as i32;
        let width = cg.size.width.round().max(0.0) as i32;
        let height = cg.size.height.round().max(0.0) as i32;
        Some(RectI32::new(left, top, left + width, top + height))
    }
}

pub fn query_proc_bsdinfo(pid: u32) -> Option<ProcBsdInfo> {
    if pid == 0 {
        return None;
    }
    let mut info = ProcBsdInfo::default();
    let size = std::mem::size_of::<ProcBsdInfo>() as c_int;
    let ret = unsafe {
        proc_pidinfo(
            pid as c_int,
            PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut ProcBsdInfo).cast::<c_void>(),
            size,
        )
    };
    if ret == size {
        Some(info)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_bsd_info_matches_macos_abi_size() {
        assert_eq!(std::mem::size_of::<ProcBsdInfo>(), 136);
        let pid = std::process::id();
        let info = query_proc_bsdinfo(pid).expect("query_proc_bsdinfo for self");
        assert_eq!(info.pbi_pid, pid);
        assert!(info.pbi_start_tvsec > 0);
    }

    #[test]
    fn cf_string_roundtrips_utf8_and_japanese() {
        let s = "crunch-mouse 日本語 テスト";
        let cf = cf_string(s).expect("create CFString");
        assert_eq!(cf_string_to_rust(cf.as_ptr()).as_deref(), Some(s));
    }
}
