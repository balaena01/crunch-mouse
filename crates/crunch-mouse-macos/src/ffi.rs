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
pub type CFRunLoopRef = *mut c_void;
pub type CFRunLoopSourceRef = CFTypeRef;
pub type CFMachPortRef = CFTypeRef;

pub type CGWindowID = u32;
pub type CGWindowListOption = u32;
pub type CGDirectDisplayID = u32;
pub type CGError = i32;
pub type CGEventSourceStateID = i32;
pub type CGEventType = u32;
pub type CGColorSpaceRef = *mut c_void;
pub type CGContextRef = *mut c_void;
pub type CGImageRef = *mut c_void;
pub type CGEventRef = CFTypeRef;
pub type CGEventSourceRef = CFTypeRef;
pub type CGEventTapProxy = *mut c_void;
pub type CGEventTapCallBack =
    unsafe extern "C" fn(CGEventTapProxy, CGEventType, CGEventRef, *mut c_void) -> CGEventRef;

pub type AXUIElementRef = CFTypeRef;
pub type AXValueRef = CFTypeRef;
pub type AXError = i32;
pub type AXValueType = u32;

pub type OSStatus = i32;
pub type EventTargetRef = *mut c_void;
pub type EventHandlerCallRef = *mut c_void;
pub type EventRef = *mut c_void;
pub type EventHandlerRef = *mut c_void;
pub type EventHotKeyRef = *mut c_void;
pub type EventHandlerUPP =
    unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

pub type ObjcId = *mut c_void;
pub type ObjcSel = *mut c_void;

pub const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
pub const K_CF_NUMBER_SINT64_TYPE: CFNumberType = 4;

pub const K_CG_WINDOW_LIST_OPTION_ALL: CGWindowListOption = 0;
pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: CGWindowListOption = 1 << 0;
pub const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: CGWindowListOption = 1 << 4;
pub const K_CG_NULL_WINDOW_ID: CGWindowID = 0;

pub const K_CG_ERROR_SUCCESS: CGError = 0;
pub const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: CGEventSourceStateID = 0;
pub const K_CG_ANY_INPUT_EVENT_TYPE: CGEventType = !0u32;
/// `kCGEventSourceStatePrivate`: a source whose modifier state is not shared with the hardware.
pub const K_CG_EVENT_SOURCE_STATE_PRIVATE: CGEventSourceStateID = -1;
/// `kCGSessionEventTap`, `kCGHeadInsertEventTap`, `kCGEventTapOptionListenOnly`.
pub const K_CG_SESSION_EVENT_TAP: u32 = 1;
pub const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
pub const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
/// `kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast` -> `[R, G, B, A]` byte order.
pub const K_CG_BITMAP_RGBA_PREMULTIPLIED: u32 = (4u32 << 12) | 1u32;

pub const K_AX_ERROR_SUCCESS: AXError = 0;
pub const K_AX_ERROR_INVALID_UI_ELEMENT: AXError = -25202;
pub const K_AX_ERROR_ATTRIBUTE_UNSUPPORTED: AXError = -25205;
pub const K_AX_ERROR_NO_VALUE: AXError = -25212;
pub const K_AX_VALUE_TYPE_CGPOINT: AXValueType = 1;
pub const K_AX_VALUE_TYPE_CGSIZE: AXValueType = 2;
pub const K_AX_VALUE_TYPE_AXERROR: AXValueType = 5;

/// Carbon `kEventClassKeyboard` (`'keyb'`), `kEventHotKeyPressed` (`5`), and parameter tags.
pub const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
pub const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
pub const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
pub const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
pub const EVENT_NOT_HANDLED_ERR: OSStatus = -9874;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EventTypeSpec {
    pub event_class: u32,
    pub event_kind: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventHotKeyID {
    pub signature: u32,
    pub id: u32,
}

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

/// `CFArrayCallBacks`. Only its address is used (`kCFTypeArrayCallBacks`).
#[repr(C)]
#[allow(dead_code)]
pub struct CFArrayCallBacks {
    version: CFIndex,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFTypeArrayCallBacks: CFArrayCallBacks;
    pub static kCFRunLoopCommonModes: CFStringRef;
    pub fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    pub fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        port: CFMachPortRef,
        order: CFIndex,
    ) -> CFRunLoopSourceRef;
    pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    pub fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    pub fn CFRunLoopRun();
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
    pub fn CFRunLoopGetMain() -> CFRunLoopRef;
    pub fn CFRunLoopStop(rl: CFRunLoopRef);
    pub static kCFRunLoopDefaultMode: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    pub fn CGWindowListCopyWindowInfo(
        option: CGWindowListOption,
        relative_to_window: CGWindowID,
    ) -> CFArrayRef;
    pub fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> u8;
    pub fn CGPreflightScreenCaptureAccess() -> u8;
    pub fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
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
    pub fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    pub fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    pub fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    pub fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    pub fn CGEventGetFlags(event: CGEventRef) -> u64;
    pub fn CGEventSetFlags(event: CGEventRef, flags: u64);
    pub fn CGEventSourceCreate(state_id: CGEventSourceStateID) -> CGEventSourceRef;
    pub fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    pub fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    pub fn CGEventPostToPid(pid: i32, event: CGEventRef);
    pub fn CGEventGetLocation(event: CFTypeRef) -> CGPoint;
    pub fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
    pub fn CGColorSpaceRelease(space: CGColorSpaceRef);
    pub fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CGColorSpaceRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    pub fn CGBitmapContextCreateImage(context: CGContextRef) -> CGImageRef;
    pub fn CGContextRelease(c: CGContextRef);
    pub fn CGImageRelease(image: CGImageRef);
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    pub fn GetEventDispatcherTarget() -> EventTargetRef;
    pub fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: usize,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    pub fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
    pub fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    pub fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    pub fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "objc")]
extern "C" {
    pub fn objc_getClass(name: *const c_char) -> ObjcId;
    pub fn sel_registerName(name: *const c_char) -> ObjcSel;
    pub fn objc_msgSend();
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXIsProcessTrusted() -> u8;
    pub fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;
    pub fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AXError;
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
    pub fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
    pub fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_seconds: f32)
        -> AXError;
    pub fn AXValueGetTypeID() -> CFTypeID;
    pub fn AXValueGetValue(
        value: AXValueRef,
        the_type: AXValueType,
        value_ptr: *mut c_void,
    ) -> u8;
}

extern "C" {
    pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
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

/// Immutable `CFArray` of `CFString`s (retained by the array).
pub fn cf_string_array(items: &[&str]) -> Option<CfOwned> {
    let owned = items
        .iter()
        .copied()
        .map(cf_string)
        .collect::<Option<Vec<_>>>()?;
    let ptrs: Vec<*const c_void> = owned.iter().map(CfOwned::as_ptr).collect();
    CfOwned::from_owned(unsafe {
        CFArrayCreate(
            ptr::null(),
            ptrs.as_ptr(),
            ptrs.len() as CFIndex,
            ptr::addr_of!(kCFTypeArrayCallBacks),
        )
    })
}

/// `RTLD_DEFAULT` lookup of an optional system symbol (absent on older macOS releases).
pub fn optional_symbol(name: &CStr) -> *mut c_void {
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) }
}

/// Input Monitoring (`CGPreflightListenEventAccess`, macOS 10.15+) without ever prompting.
/// Before 10.15 keyboard taps need Accessibility trust instead.
pub fn listen_event_access_granted() -> bool {
    let sym = optional_symbol(c"CGPreflightListenEventAccess");
    if sym.is_null() {
        return unsafe { AXIsProcessTrusted() != 0 };
    }
    let preflight = unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> bool>(sym) };
    unsafe { preflight() }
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

/// Returns `true` when this process is attached to an active macOS WindowServer GUI session.
/// Returns `false` safely on headless SSH/CI runners or when `CRUNCH_MOUSE_HEADLESS=1` is set.
pub fn has_gui_window_server_session() -> bool {
    if std::env::var("CRUNCH_MOUSE_HEADLESS").ok().as_deref() == Some("1") {
        return false;
    }
    let Some(dict) = CfOwned::from_owned(unsafe { CGSessionCopyCurrentDictionary() }) else {
        return false;
    };
    if unsafe { CFGetTypeID(dict.as_ptr()) != CFDictionaryGetTypeID() } {
        return false;
    }
    let on_console = cf_dict_get_bool(dict.as_ptr(), "kCGSSessionOnConsoleKey").unwrap_or(false);
    let login_done = cf_dict_get_bool(dict.as_ptr(), "kCGSessionLoginDoneKey").unwrap_or(true);
    let has_display = unsafe { CGMainDisplayID() != 0 };
    on_console && login_done && has_display
}

/// Creates a `CGImageRef` from a premultiplied `[R, G, B, A]` byte buffer.
/// Caller owns the returned non-null `CGImageRef` and must release it with `CGImageRelease`.
pub fn create_cg_image_from_premultiplied_rgba(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Option<CGImageRef> {
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return None;
    }
    let mut copy = rgba.to_vec();
    let color_space = unsafe { CGColorSpaceCreateDeviceRGB() };
    if color_space.is_null() {
        return None;
    }
    let ctx = unsafe {
        CGBitmapContextCreate(
            copy.as_mut_ptr().cast::<c_void>(),
            width,
            height,
            8,
            width * 4,
            color_space,
            K_CG_BITMAP_RGBA_PREMULTIPLIED,
        )
    };
    if ctx.is_null() {
        unsafe { CGColorSpaceRelease(color_space) };
        return None;
    }
    let img = unsafe { CGBitmapContextCreateImage(ctx) };
    unsafe {
        CGContextRelease(ctx);
        CGColorSpaceRelease(color_space);
    }
    if img.is_null() {
        None
    } else {
        Some(img)
    }
}

/// Looks up an Objective-C class by NUL-terminated ASCII name.
pub unsafe fn objc_class(name: &CStr) -> ObjcId {
    objc_getClass(name.as_ptr())
}

/// Registers an Objective-C selector by NUL-terminated ASCII name.
pub unsafe fn objc_sel(name: &CStr) -> ObjcSel {
    sel_registerName(name.as_ptr())
}

pub unsafe fn msg_send_id(obj: ObjcId, sel: ObjcSel) -> ObjcId {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel) -> ObjcId>(
        objc_msgSend as *const (),
    );
    f(obj, sel)
}

pub unsafe fn msg_send_void(obj: ObjcId, sel: ObjcSel) {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel)>(
        objc_msgSend as *const (),
    );
    f(obj, sel);
}

pub unsafe fn msg_send_isize(obj: ObjcId, sel: ObjcSel) -> isize {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel) -> isize>(
        objc_msgSend as *const (),
    );
    f(obj, sel)
}

pub unsafe fn msg_send_void_u8(obj: ObjcId, sel: ObjcSel, arg: u8) {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel, u8)>(
        objc_msgSend as *const (),
    );
    f(obj, sel, arg);
}

pub unsafe fn msg_send_void_isize(obj: ObjcId, sel: ObjcSel, arg: isize) {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel, isize)>(
        objc_msgSend as *const (),
    );
    f(obj, sel, arg);
}

pub unsafe fn msg_send_void_usize(obj: ObjcId, sel: ObjcSel, arg: usize) {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel, usize)>(
        objc_msgSend as *const (),
    );
    f(obj, sel, arg);
}

pub unsafe fn msg_send_void_ptr(obj: ObjcId, sel: ObjcSel, arg: *const c_void) {
    let f = std::mem::transmute::<
        *const (),
        unsafe extern "C" fn(ObjcId, ObjcSel, *const c_void),
    >(objc_msgSend as *const ());
    f(obj, sel, arg);
}

pub unsafe fn msg_send_u8_isize(obj: ObjcId, sel: ObjcSel, arg: isize) -> u8 {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel, isize) -> u8>(
        objc_msgSend as *const (),
    );
    f(obj, sel, arg)
}

pub unsafe fn msg_send_id_f64(obj: ObjcId, sel: ObjcSel, arg: f64) -> ObjcId {
    let f = std::mem::transmute::<*const (), unsafe extern "C" fn(ObjcId, ObjcSel, f64) -> ObjcId>(
        objc_msgSend as *const (),
    );
    f(obj, sel, arg)
}

pub unsafe fn msg_send_init_panel(
    obj: ObjcId,
    sel: ObjcSel,
    rect: CGRect,
    style_mask: usize,
    backing: usize,
    defer: u8,
) -> ObjcId {
    let f = std::mem::transmute::<
        *const (),
        unsafe extern "C" fn(ObjcId, ObjcSel, CGRect, usize, usize, u8) -> ObjcId,
    >(objc_msgSend as *const ());
    f(obj, sel, rect, style_mask, backing, defer)
}

pub unsafe fn msg_send_set_frame_display(obj: ObjcId, sel: ObjcSel, rect: CGRect, display: u8) {
    let f = std::mem::transmute::<
        *const (),
        unsafe extern "C" fn(ObjcId, ObjcSel, CGRect, u8),
    >(objc_msgSend as *const ());
    f(obj, sel, rect, display);
}

pub unsafe fn msg_send_next_event(
    app: ObjcId,
    sel: ObjcSel,
    mask: u64,
    until_date: ObjcId,
    mode: ObjcId,
    dequeue: u8,
) -> ObjcId {
    let f = std::mem::transmute::<
        *const (),
        unsafe extern "C" fn(ObjcId, ObjcSel, u64, ObjcId, ObjcId, u8) -> ObjcId,
    >(objc_msgSend as *const ());
    f(app, sel, mask, until_date, mode, dequeue)
}

/// Pumps AppKit/Carbon events once up to `timeout_secs` seconds on the main thread.
pub unsafe fn pump_nsapp_once(app: ObjcId, timeout_secs: f64) {
    let pool = objc_autoreleasePoolPush();
    let date_cls = objc_class(c"NSDate");
    let date = if timeout_secs <= 0.0 {
        msg_send_id(date_cls, objc_sel(c"distantPast"))
    } else {
        msg_send_id_f64(date_cls, objc_sel(c"dateWithTimeIntervalSinceNow:"), timeout_secs)
    };
    let mode = kCFRunLoopDefaultMode.cast_mut();
    let ev = msg_send_next_event(
        app,
        objc_sel(c"nextEventMatchingMask:untilDate:inMode:dequeue:"),
        u64::MAX,
        date,
        mode,
        1,
    );
    if !ev.is_null() {
        msg_send_void_ptr(app, objc_sel(c"sendEvent:"), ev.cast::<c_void>());
    }
    objc_autoreleasePoolPop(pool);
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
