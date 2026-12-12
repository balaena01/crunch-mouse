use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::window::{WindowId, WindowInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct PointI32 {
    pub x: i32,
    pub y: i32,
}

impl PointI32 {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PointF64 {
    pub x: f64,
    pub y: f64,
}

impl PointF64 {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn round_i32(self) -> PointI32 {
        PointI32 {
            x: self.x.round() as i32,
            y: self.y.round() as i32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SizeU32 {
    pub width: u32,
    pub height: u32,
}

impl SizeU32 {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI32 {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub const fn contains(&self, pt: PointI32) -> bool {
        pt.x >= self.left && pt.x < self.right && pt.y >= self.top && pt.y < self.bottom
    }

    pub fn intersect(&self, other: &RectI32) -> Option<RectI32> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        let r = RectI32::new(left, top, right, bottom);
        if r.is_empty() {
            None
        } else {
            Some(r)
        }
    }
}

/// Supported coordinate systems for FR-010.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateSpace {
    /// Virtual desktop absolute physical pixels (can be negative on multi-monitor setups).
    DesktopAbsolute,
    /// Relative to the monitor's top-left corner in physical pixels.
    Monitor,
    /// Relative to the window's outer bounding rect top-left in physical pixels.
    Window,
    /// Relative to the window's client area top-left in physical pixels.
    Client,
    /// Pixel coordinates inside a captured PNG image (accounts for downscaling/DPI).
    CaptureImage,
    /// Normalized `[0.0, 1.0]` coordinates relative to the capture rect (or client rect).
    Normalized,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub rect: RectI32,
    pub work_area: RectI32,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub is_primary: bool,
}

impl MonitorInfo {
    pub fn scale_factor(&self) -> f64 {
        if self.dpi_x == 0 {
            1.0
        } else {
            f64::from(self.dpi_x) / 96.0
        }
    }
}

/// Metadata recorded with every screenshot so stale-screenshot actions are detected (FR-010).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub snapshot_id: String,
    pub window_id: WindowId,
    pub window_rect: RectI32,
    pub client_rect: RectI32,
    /// Desktop-absolute rect corresponding to the captured image pixels.
    pub capture_rect: RectI32,
    /// Output image dimensions (may differ from `capture_rect` when scaled).
    pub image_size: SizeU32,
    pub dpi: u32,
    pub generation: u64,
    pub captured_at_ms: u64,
}

impl SnapshotMeta {
    pub fn dpi_scale(&self) -> f64 {
        if self.dpi == 0 {
            1.0
        } else {
            f64::from(self.dpi) / 96.0
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleSnapshotReason {
    WindowClosedOrReused,
    WindowMinimized,
    WindowMoved {
        expected: RectI32,
        actual: RectI32,
    },
    WindowResized {
        expected: RectI32,
        actual: RectI32,
    },
    ClientAreaChanged {
        expected: RectI32,
        actual: RectI32,
    },
    DpiChanged {
        expected: u32,
        actual: u32,
    },
    Expired {
        age_ms: u64,
        max_age_ms: u64,
    },
}

impl fmt::Display for StaleSnapshotReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowClosedOrReused => write!(f, "target window closed or HWND reused"),
            Self::WindowMinimized => write!(f, "target window is minimized"),
            Self::WindowMoved { expected, actual } => write!(
                f,
                "window moved from ({},{}) to ({},{})",
                expected.left, expected.top, actual.left, actual.top
            ),
            Self::WindowResized { expected, actual } => write!(
                f,
                "window resized from {}x{} to {}x{}",
                expected.width(),
                expected.height(),
                actual.width(),
                actual.height()
            ),
            Self::ClientAreaChanged { expected, actual } => write!(
                f,
                "client rect changed from {:?} to {:?}",
                expected, actual
            ),
            Self::DpiChanged { expected, actual } => {
                write!(f, "window DPI changed from {expected} to {actual}")
            }
            Self::Expired { age_ms, max_age_ms } => {
                write!(f, "snapshot age {age_ms}ms exceeds limit {max_age_ms}ms")
            }
        }
    }
}

/// Validates that a screenshot snapshot still matches the live window geometry and identity.
pub struct SnapshotValidator;

impl SnapshotValidator {
    pub fn validate(
        snapshot: &SnapshotMeta,
        live_window: &WindowInfo,
        now_ms: Option<u64>,
        max_age_ms: Option<u64>,
    ) -> Result<(), CoreError> {
        if snapshot.window_id != live_window.window_id {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::WindowClosedOrReused,
            });
        }
        if live_window.minimized {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::WindowMinimized,
            });
        }
        if snapshot.dpi != live_window.dpi {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::DpiChanged {
                    expected: snapshot.dpi,
                    actual: live_window.dpi,
                },
            });
        }
        if snapshot.window_rect.width() != live_window.window_rect.width()
            || snapshot.window_rect.height() != live_window.window_rect.height()
        {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::WindowResized {
                    expected: snapshot.window_rect,
                    actual: live_window.window_rect,
                },
            });
        }
        if snapshot.window_rect.left != live_window.window_rect.left
            || snapshot.window_rect.top != live_window.window_rect.top
        {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::WindowMoved {
                    expected: snapshot.window_rect,
                    actual: live_window.window_rect,
                },
            });
        }
        if snapshot.client_rect != live_window.client_rect {
            return Err(CoreError::StaleSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                reason: StaleSnapshotReason::ClientAreaChanged {
                    expected: snapshot.client_rect,
                    actual: live_window.client_rect,
                },
            });
        }
        if let (Some(now), Some(limit)) = (now_ms, max_age_ms) {
            let age = now.saturating_sub(snapshot.captured_at_ms);
            if age > limit {
                return Err(CoreError::StaleSnapshot {
                    snapshot_id: snapshot.snapshot_id.clone(),
                    reason: StaleSnapshotReason::Expired {
                        age_ms: age,
                        max_age_ms: limit,
                    },
                });
            }
        }
        Ok(())
    }
}

/// Context needed to transform points between all six coordinate spaces (FR-010).
#[derive(Debug, Clone)]
pub struct CoordinateContext {
    pub window_rect: RectI32,
    pub client_rect: RectI32,
    pub monitor_rect: RectI32,
    pub capture_rect: RectI32,
    pub image_size: SizeU32,
    pub dpi: u32,
}

impl CoordinateContext {
    pub fn from_window(window: &WindowInfo, monitor_rect: Option<RectI32>) -> Self {
        let cap = if window.client_rect.is_empty() {
            window.window_rect
        } else {
            window.client_rect
        };
        Self {
            window_rect: window.window_rect,
            client_rect: window.client_rect,
            monitor_rect: monitor_rect.unwrap_or(RectI32::new(0, 0, 1920, 1080)),
            capture_rect: cap,
            image_size: SizeU32::new(cap.width().max(1) as u32, cap.height().max(1) as u32),
            dpi: window.dpi.max(96),
        }
    }

    pub fn from_snapshot(snapshot: &SnapshotMeta, monitor_rect: Option<RectI32>) -> Self {
        Self {
            window_rect: snapshot.window_rect,
            client_rect: snapshot.client_rect,
            monitor_rect: monitor_rect.unwrap_or(RectI32::new(0, 0, 1920, 1080)),
            capture_rect: snapshot.capture_rect,
            image_size: snapshot.image_size,
            dpi: snapshot.dpi.max(96),
        }
    }

    pub fn dpi_scale(&self) -> f64 {
        f64::from(self.dpi) / 96.0
    }

    /// Convert logical DIP (96-DPI) distance to physical pixels at this context's DPI.
    pub fn logical_to_physical(&self, dip: f64) -> f64 {
        dip * self.dpi_scale()
    }

    /// Convert physical pixels at this context's DPI to logical DIP (96-DPI).
    pub fn physical_to_logical(&self, px: f64) -> f64 {
        px / self.dpi_scale()
    }

    /// Transform a point from `from` coordinate space into `to` coordinate space.
    pub fn transform(
        &self,
        pt: PointF64,
        from: CoordinateSpace,
        to: CoordinateSpace,
    ) -> Result<PointF64, CoreError> {
        if from == to {
            return Ok(pt);
        }
        let abs = self.to_desktop_absolute(pt, from)?;
        self.from_desktop_absolute(abs, to)
    }

    pub fn to_desktop_absolute(
        &self,
        pt: PointF64,
        from: CoordinateSpace,
    ) -> Result<PointF64, CoreError> {
        match from {
            CoordinateSpace::DesktopAbsolute => Ok(pt),
            CoordinateSpace::Monitor => Ok(PointF64::new(
                f64::from(self.monitor_rect.left) + pt.x,
                f64::from(self.monitor_rect.top) + pt.y,
            )),
            CoordinateSpace::Window => Ok(PointF64::new(
                f64::from(self.window_rect.left) + pt.x,
                f64::from(self.window_rect.top) + pt.y,
            )),
            CoordinateSpace::Client => Ok(PointF64::new(
                f64::from(self.client_rect.left) + pt.x,
                f64::from(self.client_rect.top) + pt.y,
            )),
            CoordinateSpace::CaptureImage => {
                if self.image_size.width == 0
                    || self.image_size.height == 0
                    || self.capture_rect.is_empty()
                {
                    return Err(CoreError::InvalidCoordinate {
                        reason: "empty capture rect or image size".into(),
                    });
                }
                let sx = f64::from(self.capture_rect.width()) / f64::from(self.image_size.width);
                let sy = f64::from(self.capture_rect.height()) / f64::from(self.image_size.height);
                Ok(PointF64::new(
                    f64::from(self.capture_rect.left) + pt.x * sx,
                    f64::from(self.capture_rect.top) + pt.y * sy,
                ))
            }
            CoordinateSpace::Normalized => {
                if !(0.0..=1.0).contains(&pt.x) || !(0.0..=1.0).contains(&pt.y) {
                    return Err(CoreError::InvalidCoordinate {
                        reason: format!(
                            "normalized coordinate ({}, {}) outside [0.0, 1.0]",
                            pt.x, pt.y
                        ),
                    });
                }
                if self.capture_rect.is_empty() {
                    return Err(CoreError::InvalidCoordinate {
                        reason: "empty capture rect for normalized transform".into(),
                    });
                }
                Ok(PointF64::new(
                    f64::from(self.capture_rect.left) + pt.x * f64::from(self.capture_rect.width()),
                    f64::from(self.capture_rect.top) + pt.y * f64::from(self.capture_rect.height()),
                ))
            }
        }
    }

    pub fn from_desktop_absolute(
        &self,
        abs: PointF64,
        to: CoordinateSpace,
    ) -> Result<PointF64, CoreError> {
        match to {
            CoordinateSpace::DesktopAbsolute => Ok(abs),
            CoordinateSpace::Monitor => Ok(PointF64::new(
                abs.x - f64::from(self.monitor_rect.left),
                abs.y - f64::from(self.monitor_rect.top),
            )),
            CoordinateSpace::Window => Ok(PointF64::new(
                abs.x - f64::from(self.window_rect.left),
                abs.y - f64::from(self.window_rect.top),
            )),
            CoordinateSpace::Client => Ok(PointF64::new(
                abs.x - f64::from(self.client_rect.left),
                abs.y - f64::from(self.client_rect.top),
            )),
            CoordinateSpace::CaptureImage => {
                if self.image_size.width == 0
                    || self.image_size.height == 0
                    || self.capture_rect.is_empty()
                {
                    return Err(CoreError::InvalidCoordinate {
                        reason: "empty capture rect or image size".into(),
                    });
                }
                let sx = f64::from(self.image_size.width) / f64::from(self.capture_rect.width());
                let sy = f64::from(self.image_size.height) / f64::from(self.capture_rect.height());
                Ok(PointF64::new(
                    (abs.x - f64::from(self.capture_rect.left)) * sx,
                    (abs.y - f64::from(self.capture_rect.top)) * sy,
                ))
            }
            CoordinateSpace::Normalized => {
                if self.capture_rect.is_empty() {
                    return Err(CoreError::InvalidCoordinate {
                        reason: "empty capture rect for normalized transform".into(),
                    });
                }
                Ok(PointF64::new(
                    (abs.x - f64::from(self.capture_rect.left))
                        / f64::from(self.capture_rect.width()),
                    (abs.y - f64::from(self.capture_rect.top))
                        / f64::from(self.capture_rect.height()),
                ))
            }
        }
    }
}
