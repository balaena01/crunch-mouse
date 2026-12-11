use crunch_mouse_runtime::HotkeyConfig;

/// Win32 modifier bit constants used by portable `HotkeyConfig`.
pub const WIN_MOD_ALT: u32 = 0x0001;
pub const WIN_MOD_CONTROL: u32 = 0x0002;
pub const WIN_MOD_SHIFT: u32 = 0x0004;
pub const WIN_MOD_WIN: u32 = 0x0008;
pub const WIN_MOD_NOREPEAT: u32 = 0x4000;

/// X11 modifier mask bit values matching `x11rb::protocol::xproto::ModMask`.
pub const X11_MOD_SHIFT: u16 = 1 << 0; // 0x0001
pub const X11_MOD_LOCK: u16 = 1 << 1; // 0x0002 (CapsLock)
pub const X11_MOD_CONTROL: u16 = 1 << 2; // 0x0004
pub const X11_MOD_M1: u16 = 1 << 3; // 0x0008 (Alt)
pub const X11_MOD_M2: u16 = 1 << 4; // 0x0010 (NumLock)
pub const X11_MOD_M4: u16 = 1 << 6; // 0x0040 (Super/Win)

/// Relevant X11 modifier bits checked when matching an incoming `KeyPress` state
/// (ignores `CapsLock`, `NumLock`, and mouse button state bits).
pub const X11_RELEVANT_MOD_MASK: u16 =
    X11_MOD_SHIFT | X11_MOD_CONTROL | X11_MOD_M1 | X11_MOD_M4;

/// Translated Linux hotkey representation usable by both X11 `grab_key` and
/// Wayland `org.freedesktop.portal.GlobalShortcuts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxHotkeySpec {
    /// Base X11 modifier bitmask (`SHIFT | CONTROL | M1 | M4`, excluding lock masks).
    pub x11_mod_bits: u16,
    /// X11 KeySym (e.g. `0xFF1B` for `XK_Escape`).
    pub x11_keysym: u32,
    /// XDG GlobalShortcuts preferred trigger string (e.g. `"CTRL+ALT+SHIFT+Escape"`).
    pub xdg_preferred_trigger: String,
    /// Human-readable trigger reason passed to `on_trigger`.
    pub trigger_label: String,
}

/// Converts portable Win32 `HotkeyConfig::modifiers` to X11 modifier mask bits.
pub fn win_modifiers_to_x11_bits(modifiers: u32) -> u16 {
    let mut bits = 0u16;
    if (modifiers & WIN_MOD_SHIFT) != 0 {
        bits |= X11_MOD_SHIFT;
    }
    if (modifiers & WIN_MOD_CONTROL) != 0 {
        bits |= X11_MOD_CONTROL;
    }
    if (modifiers & WIN_MOD_ALT) != 0 {
        bits |= X11_MOD_M1;
    }
    if (modifiers & WIN_MOD_WIN) != 0 {
        bits |= X11_MOD_M4;
    }
    bits
}

/// Expands a base X11 modifier mask into the 4 lock-key combinations
/// (`0`, `NumLock(M2)`, `CapsLock(LOCK)`, `NumLock|CapsLock`) so X11 `grab_key`
/// never misses a press when CapsLock or NumLock is active.
pub fn expand_x11_lock_masks(base_mod_bits: u16) -> [u16; 4] {
    let base = base_mod_bits & X11_RELEVANT_MOD_MASK;
    [
        base,
        base | X11_MOD_M2,
        base | X11_MOD_LOCK,
        base | X11_MOD_M2 | X11_MOD_LOCK,
    ]
}

/// Checks whether a raw X11 `KeyPressEvent::state` matches the expected `base_mod_bits`,
/// ignoring `CapsLock`, `NumLock`, and pointer button bits.
pub fn x11_state_matches_modifiers(event_state: u16, base_mod_bits: u16) -> bool {
    (event_state & X11_RELEVANT_MOD_MASK) == (base_mod_bits & X11_RELEVANT_MOD_MASK)
}

/// Converts a Win32 virtual key code (`HotkeyConfig::vk`) to `(X11 KeySym, XDG key name, display name)`.
pub fn win_vk_to_x11_keysym(vk: u32) -> Option<(u32, String, String)> {
    match vk {
        0x08 => Some((0xFF08, "BackSpace".into(), "Backspace".into())),
        0x09 => Some((0xFF09, "Tab".into(), "Tab".into())),
        0x0D => Some((0xFF0D, "Return".into(), "Enter".into())),
        0x13 => Some((0xFF13, "Pause".into(), "Pause".into())),
        0x1B => Some((0xFF1B, "Escape".into(), "Escape".into())),
        0x20 => Some((0x0020, "space".into(), "Space".into())),
        0x21 => Some((0xFF55, "Prior".into(), "PageUp".into())),
        0x22 => Some((0xFF56, "Next".into(), "PageDown".into())),
        0x23 => Some((0xFF57, "End".into(), "End".into())),
        0x24 => Some((0xFF50, "Home".into(), "Home".into())),
        0x25 => Some((0xFF51, "Left".into(), "Left".into())),
        0x26 => Some((0xFF52, "Up".into(), "Up".into())),
        0x27 => Some((0xFF53, "Right".into(), "Right".into())),
        0x28 => Some((0xFF54, "Down".into(), "Down".into())),
        0x2D => Some((0xFF63, "Insert".into(), "Insert".into())),
        0x2E => Some((0xFFFF, "Delete".into(), "Delete".into())),
        0x30..=0x39 => {
            let ch = char::from_u32(vk)?;
            Some((vk, ch.to_string(), ch.to_string()))
        }
        0x41..=0x5A => {
            let upper = char::from_u32(vk)?;
            let lower_sym = vk + 0x20;
            let lower = char::from_u32(lower_sym)?;
            Some((lower_sym, lower.to_string(), upper.to_string()))
        }
        0x70..=0x7B => {
            let n = vk - 0x70 + 1;
            let name = format!("F{n}");
            Some((0xFFBE + (vk - 0x70), name.clone(), name))
        }
        _ => None,
    }
}

/// Translates a portable `HotkeyConfig` into a `LinuxHotkeySpec`.
pub fn map_hotkey_config_to_linux(config: HotkeyConfig) -> Option<LinuxHotkeySpec> {
    let (x11_keysym, xdg_key, display_key) = win_vk_to_x11_keysym(config.vk)?;
    let x11_mod_bits = win_modifiers_to_x11_bits(config.modifiers);

    let mut xdg_parts: Vec<&str> = Vec::new();
    let mut label_parts: Vec<&str> = Vec::new();
    if (config.modifiers & WIN_MOD_CONTROL) != 0 {
        xdg_parts.push("CTRL");
        label_parts.push("Ctrl");
    }
    if (config.modifiers & WIN_MOD_ALT) != 0 {
        xdg_parts.push("ALT");
        label_parts.push("Alt");
    }
    if (config.modifiers & WIN_MOD_SHIFT) != 0 {
        xdg_parts.push("SHIFT");
        label_parts.push("Shift");
    }
    if (config.modifiers & WIN_MOD_WIN) != 0 {
        xdg_parts.push("LOGO");
        label_parts.push("Super");
    }
    xdg_parts.push(&xdg_key);
    label_parts.push(&display_key);

    Some(LinuxHotkeySpec {
        x11_mod_bits,
        x11_keysym,
        xdg_preferred_trigger: xdg_parts.join("+"),
        trigger_label: format!("global hotkey {}", label_parts.join("+")),
    })
}

/// Resolves an X11 keycode from a `GetKeyboardMapping` table for `target_keysym`.
pub fn find_keycode_in_mapping(
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: &[u32],
    target_keysym: u32,
) -> Option<u8> {
    let per = keysyms_per_keycode.max(1);
    let num_codes = keysyms.len() / per;
    // Prefer column 0 (unshifted base keysym) first.
    for idx in 0..num_codes {
        let base = idx * per;
        if keysyms[base] == target_keysym {
            return min_keycode.checked_add(idx as u8);
        }
    }
    // Fallback to any shifted/alternate column.
    for idx in 0..num_codes {
        let base = idx * per;
        for col in 1..per {
            if keysyms[base + col] == target_keysym {
                return min_keycode.checked_add(idx as u8);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkey_maps_to_ctrl_alt_shift_escape() {
        let spec = map_hotkey_config_to_linux(HotkeyConfig::default())
            .expect("default HotkeyConfig must map");
        assert_eq!(
            spec.x11_mod_bits,
            X11_MOD_CONTROL | X11_MOD_M1 | X11_MOD_SHIFT
        );
        assert_eq!(spec.x11_keysym, 0xFF1B);
        assert_eq!(spec.xdg_preferred_trigger, "CTRL+ALT+SHIFT+Escape");
        assert_eq!(spec.trigger_label, "global hotkey Ctrl+Alt+Shift+Escape");
    }

    #[test]
    fn expand_lock_masks_covers_all_four_numlock_capslock_combinations() {
        let base = X11_MOD_CONTROL | X11_MOD_M1 | X11_MOD_SHIFT;
        let masks = expand_x11_lock_masks(base);
        assert_eq!(
            masks,
            [
                base,
                base | X11_MOD_M2,
                base | X11_MOD_LOCK,
                base | X11_MOD_M2 | X11_MOD_LOCK,
            ]
        );
        for m in masks {
            assert!(x11_state_matches_modifiers(m, base));
            // Pointer button bit (e.g. Button1 = 1 << 8) must also be ignored.
            assert!(x11_state_matches_modifiers(m | (1 << 8), base));
        }
        assert!(!x11_state_matches_modifiers(X11_MOD_CONTROL, base));
    }

    #[test]
    fn maps_letters_digits_function_keys_and_rejects_unknown_vk() {
        let f12 = map_hotkey_config_to_linux(HotkeyConfig {
            modifiers: WIN_MOD_CONTROL | WIN_MOD_WIN,
            vk: 0x7B,
        })
        .expect("Ctrl+Super+F12");
        assert_eq!(f12.x11_mod_bits, X11_MOD_CONTROL | X11_MOD_M4);
        assert_eq!(f12.x11_keysym, 0xFFC9);
        assert_eq!(f12.xdg_preferred_trigger, "CTRL+LOGO+F12");

        let letter = map_hotkey_config_to_linux(HotkeyConfig {
            modifiers: WIN_MOD_ALT,
            vk: b'K' as u32,
        })
        .expect("Alt+K");
        assert_eq!(letter.x11_keysym, b'k' as u32);
        assert_eq!(letter.xdg_preferred_trigger, "ALT+k");

        assert!(map_hotkey_config_to_linux(HotkeyConfig {
            modifiers: WIN_MOD_CONTROL,
            vk: 0xFF,
        })
        .is_none());
    }

    #[test]
    fn keycode_lookup_prefers_base_column() {
        // min_keycode = 8; keycode 9 has XK_Escape in col 0, keycode 8 has it in col 1.
        let keysyms = vec![0x0000, 0xFF1B, 0xFF1B, 0x0000];
        assert_eq!(find_keycode_in_mapping(8, 2, &keysyms, 0xFF1B), Some(9));
        assert_eq!(find_keycode_in_mapping(8, 2, &keysyms, 0xFFFF), None);
    }
}
