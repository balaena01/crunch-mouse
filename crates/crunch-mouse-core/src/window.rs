use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::backend::BackendKind;
use crate::coords::RectI32;
use crate::error::CoreError;

/// Globally unique identifier for a live native OS window instance.
///
/// Combines `(hwnd / native_id, pid, process_start_time_100ns)` so that handle reuse
/// after a window closes and another process creates a window with the same native ID
/// (Win32 `HWND`, X11 `Window`, Wayland compositor handle, or macOS `CGWindowID`)
/// can never be mistaken for the original target (FR-013).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowId {
    /// OS-native window handle (`HWND` on Windows, `Window` on X11, `CGWindowID` on macOS).
    /// Kept as `hwnd` for wire/API backward compatibility; use `native_id()` in OS-agnostic code.
    pub hwnd: u64,
    pub pid: u32,
    pub process_start_time_100ns: u64,
}

impl WindowId {
    pub const fn new(hwnd: u64, pid: u32, process_start_time_100ns: u64) -> Self {
        Self {
            hwnd,
            pid,
            process_start_time_100ns,
        }
    }

    /// OS-agnostic constructor alias for `WindowId::new`.
    pub const fn from_native(native_id: u64, pid: u32, process_start_time_100ns: u64) -> Self {
        Self::new(native_id, pid, process_start_time_100ns)
    }

    /// Returns the OS-native numeric window handle (`HWND` / X11 `Window` / `CGWindowID`).
    pub const fn native_id(&self) -> u64 {
        self.hwnd
    }

    /// Canonical string form: `win:<hwnd_hex>:<pid>:<start_time_100ns>`.
    /// Preserved across platforms for backward-compatible wire & Lean 4 kernel IDs.
    pub fn canonical(&self) -> String {
        self.canonical_with_prefix("win")
    }

    /// Formats the window identifier with an explicit platform prefix (`win`, `x11`, `way`, `mac`).
    pub fn canonical_with_prefix(&self, prefix: &str) -> String {
        format!(
            "{prefix}:{:x}:{}:{}",
            self.hwnd, self.pid, self.process_start_time_100ns
        )
    }
}

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

impl FromStr for WindowId {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split(':');
        let prefix = parts.next();
        let hwnd_hex = parts.next();
        let pid_str = parts.next();
        let start_str = parts.next();
        let valid_prefix = matches!(
            prefix,
            Some("win" | "x11" | "way" | "wayland" | "mac" | "macos" | "native")
        );
        if !valid_prefix || parts.next().is_some() {
            return Err(CoreError::InvalidWindowId { raw: s.to_string() });
        }
        let hwnd = hwnd_hex
            .and_then(|v| u64::from_str_radix(v, 16).ok())
            .ok_or_else(|| CoreError::InvalidWindowId { raw: s.to_string() })?;
        let pid = pid_str
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(|| CoreError::InvalidWindowId { raw: s.to_string() })?;
        let process_start_time_100ns = start_str
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| CoreError::InvalidWindowId { raw: s.to_string() })?;
        Ok(Self {
            hwnd,
            pid,
            process_start_time_100ns,
        })
    }
}

/// Metadata for an operable top-level window (FR-013).
///
/// `title` and `class_name` originate from external processes and MUST be
/// treated as untrusted data (FR-026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: WindowId,
    pub canonical_id: String,
    pub hwnd: u64,
    pub pid: u32,
    pub process_start_time_100ns: u64,
    pub app_name: String,
    pub title: String,
    pub class_name: String,
    pub window_rect: RectI32,
    pub client_rect: RectI32,
    pub dpi: u32,
    pub visible: bool,
    pub minimized: bool,
    pub owner_agent: Option<String>,
    pub available_backends: Vec<BackendKind>,
    pub is_elevated: Option<bool>,
}

impl WindowInfo {
    /// OS-agnostic accessor for the native window handle.
    pub const fn native_id(&self) -> u64 {
        self.hwnd
    }
}
