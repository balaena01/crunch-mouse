use serde::{Deserialize, Serialize};

use crate::coords::{RectI32, SnapshotMeta};
use crate::diff::ImageDiffResult;
use crate::window::WindowId;

/// Encoded image format for VLM-optimized captures (Phase 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

fn default_png_mime() -> String {
    ImageFormat::Png.mime_type().to_string()
}

/// Protection classification for a UI element's text fields (fail-closed default: `Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldProtection {
    Public,
    Protected,
    #[default]
    Unknown,
}

/// Liveness classification for a target window (fail-closed default: `Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowLiveness {
    Alive,
    Closed,
    #[default]
    Unknown,
}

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
    #[serde(default)]
    pub protection: FieldProtection,
}

/// Snapshot of a window's structured UI tree. Marked untrusted external data (FR-026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiTreeSnapshot {
    pub window_id: WindowId,
    pub captured_at_ms: u64,
    pub untrusted_external_data: bool,
    pub element_count: usize,
    pub root: UiElementNode,
    #[serde(default)]
    pub complete: bool,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub status: CaptureStatus,
    pub meta: Option<SnapshotMeta>,
    /// Encoded image bytes (PNG or JPEG according to `mime_type`) when `status` is `CaptureStatus::Captured`.
    #[serde(skip)]
    pub png_bytes: Vec<u8>,
    /// MIME type of the encoded image bytes (`"image/png"` or `"image/jpeg"`).
    #[serde(default = "default_png_mime")]
    pub mime_type: String,
    /// Lightweight hash/digest of pixel buffer for before/after verification (FR-012).
    pub pixel_digest: Option<u64>,
    /// Optional structured diff against the previous capture of this window (FR-012 / Phase 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<ImageDiffResult>,
    /// Present when the target window was checked for secure (password) input fields before
    /// the image was released. Never contains field contents, only counts and the detector name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redaction: Option<RedactionReport>,
}

impl CaptureResult {
    pub fn failed(status: CaptureStatus) -> Self {
        Self {
            status,
            meta: None,
            png_bytes: Vec::new(),
            mime_type: ImageFormat::Png.mime_type().to_string(),
            pixel_digest: None,
            diff: None,
            redaction: None,
        }
    }
}

/// Safe metadata about secure-field masking applied to a released image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionReport {
    /// Detector that produced the regions (e.g. `uia_is_password`, `ax_secure_text_field`).
    pub source: String,
    /// Number of solid black rectangles painted on this image.
    pub masked_regions: u32,
    /// Time the detector needed, in milliseconds.
    pub scan_ms: u32,
}

/// Digest used for pre/post operation state comparison (FR-012).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSnapshotDigest {
    pub window_title: String,
    pub ui_element_summary_hash: Option<u64>,
    pub pixel_digest: Option<u64>,
}
