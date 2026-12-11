use std::path::{Path, PathBuf};

use crunch_mouse_core::{CursorColor, CursorStatus, PointI32, VirtualCursor};
use crunch_mouse_runtime::{HotkeyConfig, OverlayStats};
use serde::{Deserialize, Serialize};

/// Portable Win32 modifier flags encoded in `HotkeyConfig::modifiers`.
pub const WIN_MOD_ALT: u32 = 0x0001;
pub const WIN_MOD_CONTROL: u32 = 0x0002;
pub const WIN_MOD_SHIFT: u32 = 0x0004;
pub const WIN_MOD_WIN: u32 = 0x0008;

/// macOS Carbon `HIToolbox/Events.h` modifier constants for `RegisterEventHotKey`.
pub const CARBON_CMD_KEY: u32 = 1 << 8; // 0x0100
pub const CARBON_SHIFT_KEY: u32 = 1 << 9; // 0x0200
pub const CARBON_OPTION_KEY: u32 = 1 << 11; // 0x0800
pub const CARBON_CONTROL_KEY: u32 = 1 << 12; // 0x1000

/// macOS Carbon virtual key code for Escape (`kVK_Escape`).
pub const K_VK_ESCAPE: u32 = 0x35;

/// Logical dimensions (points / 1x pixels) of each macOS transparent cursor panel.
pub const OVERLAY_PANEL_W: i32 = 240;
pub const OVERLAY_PANEL_H: i32 = 64;
/// Hotspot offset inside the cursor panel where the cursor tip sits.
pub const OVERLAY_HOTSPOT_X: i32 = 16;
pub const OVERLAY_HOTSPOT_Y: i32 = 16;

/// Translated macOS Carbon hotkey specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacHotkeySpec {
    pub key_code: u32,
    pub modifiers: u32,
    pub trigger_label: String,
}

/// Converts portable Win32 `HotkeyConfig::modifiers` into Carbon `RegisterEventHotKey` flags.
pub fn win_modifiers_to_carbon(modifiers: u32) -> u32 {
    let mut out = 0u32;
    if (modifiers & WIN_MOD_CONTROL) != 0 {
        out |= CARBON_CONTROL_KEY;
    }
    if (modifiers & WIN_MOD_ALT) != 0 {
        out |= CARBON_OPTION_KEY;
    }
    if (modifiers & WIN_MOD_SHIFT) != 0 {
        out |= CARBON_SHIFT_KEY;
    }
    if (modifiers & WIN_MOD_WIN) != 0 {
        out |= CARBON_CMD_KEY;
    }
    out
}

/// Converts a Win32 virtual key code (`HotkeyConfig::vk`) to `(Carbon kVK_*, display name)`.
pub fn win_vk_to_carbon_keycode(vk: u32) -> Option<(u32, String)> {
    let pair: (u32, &str) = match vk {
        0x08 => (0x33, "Backspace"),
        0x09 => (0x30, "Tab"),
        0x0D => (0x24, "Return"),
        0x1B => (K_VK_ESCAPE, "Escape"),
        0x20 => (0x31, "Space"),
        0x21 => (0x74, "PageUp"),
        0x22 => (0x79, "PageDown"),
        0x23 => (0x77, "End"),
        0x24 => (0x73, "Home"),
        0x25 => (0x7B, "Left"),
        0x26 => (0x7E, "Up"),
        0x27 => (0x7C, "Right"),
        0x28 => (0x7D, "Down"),
        0x2E => (0x75, "ForwardDelete"),
        0x30 => (0x1D, "0"),
        0x31 => (0x12, "1"),
        0x32 => (0x13, "2"),
        0x33 => (0x14, "3"),
        0x34 => (0x15, "4"),
        0x35 => (0x17, "5"),
        0x36 => (0x16, "6"),
        0x37 => (0x1A, "7"),
        0x38 => (0x1C, "8"),
        0x39 => (0x19, "9"),
        0x41 => (0x00, "A"),
        0x42 => (0x0B, "B"),
        0x43 => (0x08, "C"),
        0x44 => (0x02, "D"),
        0x45 => (0x0E, "E"),
        0x46 => (0x03, "F"),
        0x47 => (0x05, "G"),
        0x48 => (0x04, "H"),
        0x49 => (0x22, "I"),
        0x4A => (0x26, "J"),
        0x4B => (0x28, "K"),
        0x4C => (0x25, "L"),
        0x4D => (0x2E, "M"),
        0x4E => (0x2D, "N"),
        0x4F => (0x1F, "O"),
        0x50 => (0x23, "P"),
        0x51 => (0x0C, "Q"),
        0x52 => (0x0F, "R"),
        0x53 => (0x01, "S"),
        0x54 => (0x11, "T"),
        0x55 => (0x20, "U"),
        0x56 => (0x09, "V"),
        0x57 => (0x0D, "W"),
        0x58 => (0x07, "X"),
        0x59 => (0x10, "Y"),
        0x5A => (0x06, "Z"),
        0x70 => (0x7A, "F1"),
        0x71 => (0x78, "F2"),
        0x72 => (0x63, "F3"),
        0x73 => (0x76, "F4"),
        0x74 => (0x60, "F5"),
        0x75 => (0x61, "F6"),
        0x76 => (0x62, "F7"),
        0x77 => (0x64, "F8"),
        0x78 => (0x65, "F9"),
        0x79 => (0x6D, "F10"),
        0x7A => (0x67, "F11"),
        0x7B => (0x6F, "F12"),
        _ => return None,
    };
    Some((pair.0, pair.1.to_string()))
}

/// Maps a portable `HotkeyConfig` into macOS Carbon `RegisterEventHotKey` parameters.
pub fn map_hotkey_config_to_macos(config: HotkeyConfig) -> Option<MacHotkeySpec> {
    let (key_code, key_label) = win_vk_to_carbon_keycode(config.vk)?;
    let modifiers = win_modifiers_to_carbon(config.modifiers);

    let mut parts: Vec<&str> = Vec::new();
    if (config.modifiers & WIN_MOD_CONTROL) != 0 {
        parts.push("Ctrl");
    }
    if (config.modifiers & WIN_MOD_ALT) != 0 {
        parts.push("Option");
    }
    if (config.modifiers & WIN_MOD_SHIFT) != 0 {
        parts.push("Shift");
    }
    if (config.modifiers & WIN_MOD_WIN) != 0 {
        parts.push("Command");
    }
    parts.push(&key_label);

    Some(MacHotkeySpec {
        key_code,
        modifiers,
        trigger_label: format!("global hotkey {}", parts.join("+")),
    })
}

/// Resolves the `crunch-mouse` executable path to spawn hidden macOS helper subcommands.
///
/// Prefers `env_override` if valid, then `current_exe` when it is the `crunch-mouse` CLI binary,
/// and falls back to a sibling `../crunch-mouse` binary (useful when invoked from `target/debug/deps`
/// integration tests).
pub fn select_helper_executable(
    current_exe: Option<&Path>,
    env_override: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = env_override.filter(|p| p.is_file()) {
        return Some(p.to_path_buf());
    }
    let exe = current_exe?;
    if exe.file_stem().and_then(|s| s.to_str()) == Some("crunch-mouse") {
        return Some(exe.to_path_buf());
    }
    let sibling = exe.parent()?.parent()?.join("crunch-mouse");
    if sibling.is_file() {
        return Some(sibling);
    }
    None
}

/// JSON Lines events sent from `crunch-mouse macos-hotkey-helper` stdout to the parent process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HotkeyHelperEvent {
    Ready { registered: bool, label: String },
    Triggered { reason: String },
    Unavailable { reason: String },
}

/// JSON Lines commands sent from the parent process to `crunch-mouse macos-overlay-helper` stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OverlayHelperCommand {
    Sync { cursors: Vec<VirtualCursor> },
    Shutdown,
}

/// JSON Lines status events sent from `crunch-mouse macos-overlay-helper` stdout to the parent process.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OverlayHelperEvent {
    Ready {
        window_ids: Vec<u64>,
        stats: OverlayStats,
    },
    State {
        window_ids: Vec<u64>,
        stats: OverlayStats,
    },
    Unavailable {
        reason: String,
    },
}

/// Encodes any helper message as a single newline-terminated JSON line.
pub fn encode_json_line<T: Serialize>(value: &T) -> Option<String> {
    let mut s = serde_json::to_string(value).ok()?;
    s.push('\n');
    Some(s)
}

/// Decodes a single JSON line produced by a helper process.
pub fn decode_json_line<T: for<'de> Deserialize<'de>>(line: &str) -> Option<T> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// Converts a top-left desktop cursor position into Cocoa bottom-left `NSRect` coordinates
/// `(origin_x, origin_y, width, height)` for the transparent cursor `NSPanel`.
pub fn desktop_top_left_to_cocoa_rect(
    cursor_pos: PointI32,
    primary_display_height: f64,
) -> (f64, f64, f64, f64) {
    let top_left_x = f64::from(cursor_pos.x - OVERLAY_HOTSPOT_X);
    let top_left_y = f64::from(cursor_pos.y - OVERLAY_HOTSPOT_Y);
    let w = f64::from(OVERLAY_PANEL_W);
    let h = f64::from(OVERLAY_PANEL_H);
    let cocoa_y = primary_display_height - (top_left_y + h);
    (top_left_x, cocoa_y, w, h)
}

/// Renders a virtual cursor (colored arrow + halo circle + name pill + optional progress bar)
/// into a premultiplied RGBA8 bitmap buffer (`OVERLAY_PANEL_W x OVERLAY_PANEL_H`) ready for
/// `CGBitmapContextCreate` + `CALayer.setContents:`.
pub fn render_cursor_rgba_premultiplied(cursor: &VirtualCursor) -> (usize, usize, Vec<u8>) {
    let w = OVERLAY_PANEL_W as usize;
    let h = OVERLAY_PANEL_H as usize;
    let mut canvas = RgbaCanvas::new(w, h);

    let accent = cursor.color;
    let hx = OVERLAY_HOTSPOT_X;
    let hy = OVERLAY_HOTSPOT_Y;

    // 1. Subtle colored ring/halo centered on hotspot so the cursor stays easy to spot.
    canvas.draw_circle_outline(
        hx,
        hy,
        11,
        2,
        CursorColor::rgba(accent.r, accent.g, accent.b, 170),
    );

    // 2. Crisp pointer arrow with white border and accent fill anchored at (hx, hy).
    let white_border = CursorColor::rgba(255, 255, 255, 250);
    let arrow_fill = CursorColor::rgba(accent.r, accent.g, accent.b, 245);
    for dy in 0..=16 {
        let max_dx = if dy <= 11 { dy } else { (16 - dy).min(5) };
        for dx in 0..=max_dx {
            let is_border = dx == 0 || dx == max_dx || dy == 11 || dy == 16;
            let color = if is_border { white_border } else { arrow_fill };
            canvas.blend_pixel(hx + dx, hy + dy, color);
        }
    }

    // 3. Name pill next to the arrow showing character_name (or agent_id) and status dot.
    let display_name = cursor
        .character_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(cursor.agent_id.as_str());
    let truncated: String = display_name.chars().take(24).collect();
    let has_progress = cursor.task_progress.is_some();

    let pill_x = hx + 18;
    let pill_y = hy + 4;
    let text_w = (truncated.chars().count() as i32) * 6;
    let pill_w = (22 + text_w + 10).clamp(64, OVERLAY_PANEL_W - pill_x - 4);
    let pill_h = if has_progress { 32 } else { 22 };

    // Dark translucent background pill + colored accent border.
    canvas.fill_rounded_rect(
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        6,
        CursorColor::rgba(20, 24, 34, 215),
    );
    canvas.stroke_rect(
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        CursorColor::rgba(accent.r, accent.g, accent.b, 235),
    );

    // Status dot on the left of the pill.
    let dot_color = match cursor.status {
        CursorStatus::Working => CursorColor::rgba(accent.r, accent.g, accent.b, 255),
        CursorStatus::Idle => CursorColor::rgba(140, 220, 160, 255),
        CursorStatus::Paused | CursorStatus::PausedByHuman => CursorColor::rgba(255, 195, 50, 255),
        CursorStatus::Stopped => CursorColor::rgba(245, 75, 75, 255),
    };
    canvas.fill_circle(pill_x + 9, pill_y + 11, 4, dot_color);

    // Label text rendered with crisp 5x7 pixel font.
    canvas.draw_text_5x7(
        pill_x + 18,
        pill_y + 7,
        &truncated,
        pill_x + pill_w - 6,
        CursorColor::rgba(245, 248, 255, 250),
    );

    // 4. Optional progress bar along the lower strip of the pill.
    if let Some(pct) = cursor.task_progress {
        let clamped = pct.min(100);
        let bar_x = pill_x + 6;
        let bar_y = pill_y + 22;
        let bar_w = (pill_w - 12).max(8);
        let bar_h = 5;
        canvas.fill_rect(
            bar_x,
            bar_y,
            bar_w,
            bar_h,
            CursorColor::rgba(255, 255, 255, 55),
        );
        let fill_w = ((i32::from(clamped) * bar_w) + 50) / 100;
        if fill_w > 0 {
            canvas.fill_rect(
                bar_x,
                bar_y,
                fill_w.min(bar_w),
                bar_h,
                CursorColor::rgba(accent.r, accent.g, accent.b, 250),
            );
        }
    }

    (canvas.w, canvas.h, canvas.buf)
}

struct RgbaCanvas {
    w: usize,
    h: usize,
    buf: Vec<u8>,
}

impl RgbaCanvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            buf: vec![0u8; w * h * 4],
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, color: CursorColor) {
        if x < 0 || y < 0 || color.a == 0 {
            return;
        }
        let ux = x as usize;
        let uy = y as usize;
        if ux >= self.w || uy >= self.h {
            return;
        }
        let idx = (uy * self.w + ux) * 4;
        let sa = u32::from(color.a);
        let inv = 255 - sa;
        let sr_p = (u32::from(color.r) * sa + 127) / 255;
        let sg_p = (u32::from(color.g) * sa + 127) / 255;
        let sb_p = (u32::from(color.b) * sa + 127) / 255;

        let dr_p = u32::from(self.buf[idx]);
        let dg_p = u32::from(self.buf[idx + 1]);
        let db_p = u32::from(self.buf[idx + 2]);
        let da = u32::from(self.buf[idx + 3]);

        self.buf[idx] = (sr_p + (dr_p * inv + 127) / 255).min(255) as u8;
        self.buf[idx + 1] = (sg_p + (dg_p * inv + 127) / 255).min(255) as u8;
        self.buf[idx + 2] = (sb_p + (db_p * inv + 127) / 255).min(255) as u8;
        self.buf[idx + 3] = (sa + (da * inv + 127) / 255).min(255) as u8;
    }

    fn fill_rect(&mut self, x: i32, y: i32, rw: i32, rh: i32, color: CursorColor) {
        for py in y..(y + rh) {
            for px in x..(x + rw) {
                self.blend_pixel(px, py, color);
            }
        }
    }

    fn fill_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        rw: i32,
        rh: i32,
        radius: i32,
        color: CursorColor,
    ) {
        let r = radius.min(rw / 2).min(rh / 2);
        for dy in 0..rh {
            for dx in 0..rw {
                let cx = if dx < r {
                    r - dx
                } else if dx >= rw - r {
                    dx - (rw - r - 1)
                } else {
                    0
                };
                let cy = if dy < r {
                    r - dy
                } else if dy >= rh - r {
                    dy - (rh - r - 1)
                } else {
                    0
                };
                if cx * cx + cy * cy <= r * r {
                    self.blend_pixel(x + dx, y + dy, color);
                }
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, rw: i32, rh: i32, color: CursorColor) {
        for dx in 1..(rw - 1) {
            self.blend_pixel(x + dx, y, color);
            self.blend_pixel(x + dx, y + rh - 1, color);
        }
        for dy in 1..(rh - 1) {
            self.blend_pixel(x, y + dy, color);
            self.blend_pixel(x + rw - 1, y + dy, color);
        }
    }

    fn fill_circle(&mut self, cx: i32, cy: i32, radius: i32, color: CursorColor) {
        let r2 = radius * radius;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= r2 {
                    self.blend_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    fn draw_circle_outline(
        &mut self,
        cx: i32,
        cy: i32,
        radius: i32,
        thickness: i32,
        color: CursorColor,
    ) {
        let outer2 = radius * radius;
        let inner = (radius - thickness).max(0);
        let inner2 = inner * inner;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                let d2 = dx * dx + dy * dy;
                if d2 <= outer2 && d2 >= inner2 {
                    self.blend_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    fn draw_text_5x7(
        &mut self,
        start_x: i32,
        start_y: i32,
        text: &str,
        max_x: i32,
        color: CursorColor,
    ) {
        let mut x = start_x;
        for ch in text.chars() {
            if x + 5 > max_x {
                break;
            }
            let glyph = glyph_5x7(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        self.blend_pixel(x + col, start_y + row as i32, color);
                    }
                }
            }
            x += 6;
        }
    }
}

/// Compact 5x7 monochrome bitmap font (uppercase/digits/punctuation; lowercase maps cleanly).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '-' => [0, 0, 0, 0b11111, 0, 0, 0],
        '_' => [0, 0, 0, 0, 0, 0, 0b11111],
        '.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        ':' => [0, 0b01100, 0b01100, 0, 0b01100, 0b01100, 0],
        '/' => [0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0, 0],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        _ => [0b01110, 0b10001, 0b10101, 0b10101, 0b10101, 0b10001, 0b01110],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkey_maps_to_carbon_ctrl_option_shift_escape() {
        let spec = map_hotkey_config_to_macos(HotkeyConfig::default())
            .expect("default HotkeyConfig must map to Carbon");
        assert_eq!(spec.key_code, K_VK_ESCAPE);
        assert_eq!(
            spec.modifiers,
            CARBON_CONTROL_KEY | CARBON_OPTION_KEY | CARBON_SHIFT_KEY
        );
        assert_eq!(spec.trigger_label, "global hotkey Ctrl+Option+Shift+Escape");
    }

    #[test]
    fn maps_command_function_and_letter_keys_and_rejects_unknown() {
        let cmd_q = map_hotkey_config_to_macos(HotkeyConfig {
            modifiers: WIN_MOD_WIN | WIN_MOD_SHIFT,
            vk: b'Q' as u32,
        })
        .expect("Shift+Command+Q");
        assert_eq!(cmd_q.key_code, 0x0C);
        assert_eq!(cmd_q.modifiers, CARBON_CMD_KEY | CARBON_SHIFT_KEY);
        assert_eq!(cmd_q.trigger_label, "global hotkey Shift+Command+Q");

        let f12 = map_hotkey_config_to_macos(HotkeyConfig {
            modifiers: WIN_MOD_CONTROL,
            vk: 0x7B,
        })
        .expect("Ctrl+F12");
        assert_eq!(f12.key_code, 0x6F);

        assert!(map_hotkey_config_to_macos(HotkeyConfig {
            modifiers: WIN_MOD_CONTROL,
            vk: 0xFF,
        })
        .is_none());
    }

    #[test]
    fn overlay_and_hotkey_helper_json_lines_roundtrip() {
        let mut cur = VirtualCursor::new("agent-alpha", "cur-1", CursorColor::for_index(1));
        cur.position = PointI32::new(320, 180);
        cur.character_name = Some("Nova".into());
        cur.task_progress = Some(65);
        cur.status = CursorStatus::Working;

        let cmd = OverlayHelperCommand::Sync {
            cursors: vec![cur.clone()],
        };
        let line = encode_json_line(&cmd).expect("encode sync cmd");
        assert!(line.ends_with('\n'));
        let decoded: OverlayHelperCommand = decode_json_line(&line).expect("decode sync cmd");
        assert_eq!(decoded, cmd);

        let ev = OverlayHelperEvent::State {
            window_ids: vec![4242, 4243],
            stats: OverlayStats {
                frames_rendered: 3,
                visible_cursors: 1,
                ..Default::default()
            },
        };
        let ev_line = encode_json_line(&ev).expect("encode overlay event");
        let decoded_ev: OverlayHelperEvent = decode_json_line(&ev_line).expect("decode event");
        match decoded_ev {
            OverlayHelperEvent::State { window_ids, stats } => {
                assert_eq!(window_ids, vec![4242, 4243]);
                assert_eq!(stats.frames_rendered, 3);
                assert_eq!(stats.visible_cursors, 1);
            }
            other => panic!("unexpected event variant: {other:?}"),
        }

        let hk = HotkeyHelperEvent::Triggered {
            reason: "global hotkey Ctrl+Option+Shift+Escape".into(),
        };
        let hk_line = encode_json_line(&hk).expect("encode hotkey event");
        assert_eq!(decode_json_line::<HotkeyHelperEvent>(&hk_line), Some(hk));
    }

    #[test]
    fn converts_top_left_desktop_coords_to_cocoa_bottom_left_rect() {
        let (x, y, w, h) = desktop_top_left_to_cocoa_rect(PointI32::new(100, 50), 900.0);
        assert_eq!(x, f64::from(100 - OVERLAY_HOTSPOT_X));
        assert_eq!(w, f64::from(OVERLAY_PANEL_W));
        assert_eq!(h, f64::from(OVERLAY_PANEL_H));
        // top_left_y = 34, bottom_y = 34 + 64 = 98 -> cocoa_y = 900 - 98 = 802.
        assert_eq!(y, 802.0);
    }

    #[test]
    fn renders_premultiplied_cursor_with_transparent_background_and_progress_bar() {
        let mut cur = VirtualCursor::new("agent-1", "cur-1", CursorColor::for_index(0));
        cur.character_name = Some("Kujira".into());
        cur.task_progress = Some(0);
        let (w, h, buf0) = render_cursor_rgba_premultiplied(&cur);
        assert_eq!(w, OVERLAY_PANEL_W as usize);
        assert_eq!(h, OVERLAY_PANEL_H as usize);
        assert_eq!(buf0.len(), w * h * 4);
        // Bottom-right corner must remain completely transparent.
        assert_eq!(buf0[(w * h - 1) * 4 + 3], 0);
        // Hotspot pixel must be opaque white/colored arrow tip.
        let tip_idx = ((OVERLAY_HOTSPOT_Y as usize) * w + (OVERLAY_HOTSPOT_X as usize)) * 4;
        assert!(buf0[tip_idx + 3] > 200);

        cur.task_progress = Some(100);
        let (_, _, buf100) = render_cursor_rgba_premultiplied(&cur);
        assert_ne!(
            buf0, buf100,
            "100% progress bar must render visibly different pixels from 0%"
        );
    }
}
