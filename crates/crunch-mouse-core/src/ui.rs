use serde::{Deserialize, Serialize};

use crate::coords::{RectI32, SnapshotMeta};
use crate::window::WindowId;

/// Structured UI element node from UI Automation or DOM (FR-011).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElementNode {
    pub element_id: String,
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    pub class_name: String,
    pub bounding_rect: RectI32,
    pub enabled: bool,
    pub offscreen: bool,
    pub value: Option<String>,
    pub toggle_state: Option<String>,
    pub supported_patterns: Vec<String>,
    pub parent_id: Option<String>,
    pub children: Vec<UiElementNode>,
}

/// Snapshot of a window's structured UI tree. Marked untrusted external data (FR-026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiTreeSnapshot {
    pub window_id: WindowId,
    pub captured_at_ms: u64,
    pub untrusted_external_data: bool,
    pub element_count: usize,
    pub root: UiElementNode,
}

/// Capture target specification (FR-009).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Window,
    Client,
    SubRect { rect: RectI32 },
    Monitor { monitor_id: Option<String> },
    Desktop,
    UiElement { element_id: String },
}

/// Explicit capture status so failures are never returned as silent black frames (FR-009).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CaptureStatus {
    Captured { method: String },
    Minimized,
    ProtectedContent,
    WindowNotFound,
    Unavailable { reason: String },
}

/// Result of a capture request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub status: CaptureStatus,
    pub meta: Option<SnapshotMeta>,
    /// PNG bytes when `status` is `CaptureStatus::Captured`.
    #[serde(skip)]
    pub png_bytes: Vec<u8>,
    /// Lightweight hash/digest of pixel buffer for before/after verification (FR-012).
    pub pixel_digest: Option<u64>,
}

/// Digest used for pre/post operation state comparison (FR-012).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSnapshotDigest {
    pub window_title: String,
    pub ui_element_summary_hash: Option<u64>,
    pub pixel_digest: Option<u64>,
}
