use serde::{Deserialize, Serialize};

use crate::coords::PointI32;
use crate::permissions::AgentPermissions;
use crate::window::WindowId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStatus {
    #[default]
    Idle,
    Working,
    Paused,
    PausedByHuman,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MouseButtonState {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
}

impl MouseButtonState {
    pub fn any_pressed(&self) -> bool {
        self.left || self.right || self.middle
    }

    pub fn set(&mut self, button: MouseButton, pressed: bool) {
        match button {
            MouseButton::Left => self.left = pressed,
            MouseButton::Right => self.right = pressed,
            MouseButton::Middle => self.middle = pressed,
        }
    }

    pub fn pressed_buttons(&self) -> Vec<MouseButton> {
        let mut out = Vec::new();
        if self.left {
            out.push(MouseButton::Left);
        }
        if self.right {
            out.push(MouseButton::Right);
        }
        if self.middle {
            out.push(MouseButton::Middle);
        }
        out
    }

    pub fn clear(&mut self) {
        self.left = false;
        self.right = false;
        self.middle = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DragState {
    pub active: bool,
    pub button: MouseButton,
    pub origin: PointI32,
    pub current: PointI32,
    pub path: Vec<PointI32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScrollState {
    pub delta_x: i32,
    pub delta_y: i32,
    pub last_updated_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl CursorColor {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Distinct palette for multi-agent virtual cursors.
    pub fn for_index(index: usize) -> Self {
        const PALETTE: [CursorColor; 6] = [
            CursorColor::rgba(0, 180, 255, 235),  // Cyan
            CursorColor::rgba(255, 110, 64, 235), // Coral
            CursorColor::rgba(80, 210, 120, 235), // Mint
            CursorColor::rgba(190, 110, 255, 235), // Violet
            CursorColor::rgba(255, 200, 50, 235), // Amber
            CursorColor::rgba(255, 95, 165, 235), // Magenta
        ];
        PALETTE[index % PALETTE.len()]
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        let s = hex.trim().trim_start_matches('#');
        match s.len() {
            6 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                Some(Self::rgba(r, g, b, 235))
            }
            8 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                let a = u8::from_str_radix(&s[6..8], 16).ok()?;
                Some(Self::rgba(r, g, b, a))
            }
            _ => None,
        }
    }
}

impl Default for CursorColor {
    fn default() -> Self {
        Self::for_index(0)
    }
}

/// Optional Crunch Code character branding & task metadata attached to a virtual cursor (Phase 3).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CharacterProfile {
    pub character_id: Option<String>,
    pub character_name: Option<String>,
    pub icon_path: Option<String>,
}

/// Complete state for a single independent virtual cursor (FR-001 / FR-002 / FR-003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualCursor {
    pub agent_id: String,
    pub cursor_id: String,
    pub target_window: Option<WindowId>,
    /// Current desktop-absolute position of this virtual cursor.
    pub position: PointI32,
    pub buttons: MouseButtonState,
    pub dragging: Option<DragState>,
    pub scroll: ScrollState,
    pub visible: bool,
    pub color: CursorColor,
    pub permissions: AgentPermissions,
    pub task_id: Option<String>,
    pub task_progress: Option<u8>,
    pub character_id: Option<String>,
    pub character_name: Option<String>,
    pub icon_path: Option<String>,
    pub status: CursorStatus,
    pub activity_label: String,
    pub last_click_ms: Option<u64>,
    pub last_click_pos: Option<PointI32>,
    /// Held virtual keys for clean release on abort / emergency stop (FR-019 / FR-027).
    pub held_keys: Vec<String>,
}

impl VirtualCursor {
    pub fn new(
        agent_id: impl Into<String>,
        cursor_id: impl Into<String>,
        color: CursorColor,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            cursor_id: cursor_id.into(),
            target_window: None,
            position: PointI32::default(),
            buttons: MouseButtonState::default(),
            dragging: None,
            scroll: ScrollState::default(),
            visible: true,
            color,
            permissions: AgentPermissions::default(),
            task_id: None,
            task_progress: None,
            character_id: None,
            character_name: None,
            icon_path: None,
            status: CursorStatus::Idle,
            activity_label: String::new(),
            last_click_ms: None,
            last_click_pos: None,
            held_keys: Vec::new(),
        }
    }

    pub fn apply_character_profile(&mut self, profile: &CharacterProfile) {
        if profile.character_id.is_some() {
            self.character_id = profile.character_id.clone();
        }
        if profile.character_name.is_some() {
            self.character_name = profile.character_name.clone();
        }
        if profile.icon_path.is_some() {
            self.icon_path = profile.icon_path.clone();
        }
    }
}
