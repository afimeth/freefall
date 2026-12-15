//! Core key names to X keysyms (RemoteDesktop portal) and Linux evdev codes
//! (uinput fallback). Pure: no D-Bus, no device, tested on any OS.
//!
//! The named keys mirror the Windows `NAMED` list in
//! `clients/windows/src/keys.rs` and give each name the same meaning:
//! `delete` is the key left of Return (BackSpace, as on a Mac keyboard),
//! `forwarddelete` is Delete, `cmd`/`win` are Super, `option`/`alt` are Alt,
//! `control`/`ctrl` are Control. Function keys are F1 to F12. Any other key is
//! a single character: letters, digits and punctuation.

use freefall_client_core::lines::Button;

/// (name, X keysym, evdev KEY_* code)
const NAMED: &[(&str, u32, u16)] = &[
    ("delete", 0xff08, 14),      // BackSpace / KEY_BACKSPACE
    ("backspace", 0xff08, 14),
    ("tab", 0xff09, 15),         // Tab / KEY_TAB
    ("return", 0xff0d, 28),      // Return / KEY_ENTER
    ("enter", 0xff0d, 28),
    ("capslock", 0xffe5, 58),    // Caps_Lock / KEY_CAPSLOCK
    ("escape", 0xff1b, 1),       // Escape / KEY_ESC
    ("esc", 0xff1b, 1),
    ("space", 0x0020, 57),       // space / KEY_SPACE
    ("pageup", 0xff55, 104),     // Prior / KEY_PAGEUP
    ("pagedown", 0xff56, 109),   // Next / KEY_PAGEDOWN
    ("end", 0xff57, 107),
    ("home", 0xff50, 102),
    ("left", 0xff51, 105),
    ("up", 0xff52, 103),
    ("right", 0xff53, 106),
    ("down", 0xff54, 108),
    ("forwarddelete", 0xffff, 111), // Delete / KEY_DELETE
    ("help", 0xff6a, 138),
    ("cmd", 0xffeb, 125),        // Super_L / KEY_LEFTMETA
    ("win", 0xffeb, 125),
    ("rightcmd", 0xffec, 126),   // Super_R / KEY_RIGHTMETA
    ("shift", 0xffe1, 42),       // Shift_L / KEY_LEFTSHIFT
    ("rightshift", 0xffe2, 54),
    ("control", 0xffe3, 29),     // Control_L / KEY_LEFTCTRL
    ("ctrl", 0xffe3, 29),
    ("rightcontrol", 0xffe4, 97),
    ("option", 0xffe9, 56),      // Alt_L / KEY_LEFTALT
    ("alt", 0xffe9, 56),
    ("rightoption", 0xffea, 100), // Alt_R / KEY_RIGHTALT
    ("mute", 0x1008ff12, 113),   // XF86AudioMute / KEY_MUTE
    ("volumedown", 0x1008ff11, 114),
    ("volumeup", 0x1008ff13, 115),
];

/// Every named key, for coverage tests and the uinput key bits.
pub fn named_keys() -> impl Iterator<Item = &'static str> {
    NAMED.iter().map(|(n, _, _)| *n)
}

pub const KEY_LEFTSHIFT: u16 = 42;
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
/// RemoteDesktop `NotifyPointerAxisDiscrete` axes.
pub const AXIS_VERTICAL: u32 = 0;
pub const AXIS_HORIZONTAL: u32 = 1;

fn function_key(k: &str) -> Option<u16> {
    let n = k.strip_prefix('f')?.parse::<u16>().ok()?;
    (1..=12).contains(&n).then_some(n)
}

fn single_char(k: &str) -> Option<char> {
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// X keysym for a core key name (case-insensitive), or None if unknown.
pub fn keysym(name: &str) -> Option<u32> {
    let k = name.to_lowercase();
    if let Some((_, sym, _)) = NAMED.iter().find(|(n, _, _)| *n == k) {
        return Some(*sym);
    }
    if let Some(n) = function_key(&k) {
        return Some(0xffbe + n as u32 - 1); // F1 = 0xffbe
    }
    let c = single_char(&k)?;
    if c.is_control() || c.is_whitespace() {
        return None;
    }
    Some(unicode_keysym(c))
}

/// The keysym that types `c`: Latin-1 characters use their own keysym, every
/// other character `0x01000000 + codepoint` (the X11 Unicode keysym range),
/// which the compositor types without depending on the user's layout.
/// Newline, carriage return and tab become Return and Tab.
pub fn unicode_keysym(c: char) -> u32 {
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        c => 0x0100_0000 + c as u32,
    }
}

/// evdev button code (`NotifyPointerButton` and uinput).
pub fn evdev_button(b: Button) -> u32 {
    match b {
        Button::Left => BTN_LEFT,
        Button::Right => BTN_RIGHT,
        Button::Middle => BTN_MIDDLE,
    }
}

/// US-layout evdev key for one ASCII character: (KEY_* code, needs shift).
pub fn us_char(c: char) -> Option<(u16, bool)> {
    const ROW: &[(char, char, u16)] = &[
        ('1', '!', 2), ('2', '@', 3), ('3', '#', 4), ('4', '$', 5), ('5', '%', 6), ('6', '^', 7),
        ('7', '&', 8), ('8', '*', 9), ('9', '(', 10), ('0', ')', 11), ('-', '_', 12), ('=', '+', 13),
        ('[', '{', 26), (']', '}', 27), (';', ':', 39), ('\'', '"', 40), ('`', '~', 41), ('\\', '|', 43),
        (',', '<', 51), ('.', '>', 52), ('/', '?', 53),
    ];
    const LETTERS: &[u16; 26] = &[
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,
    ];
    match c {
        'a'..='z' => Some((LETTERS[(c as u8 - b'a') as usize], false)),
        'A'..='Z' => Some((LETTERS[(c as u8 - b'A') as usize], true)),
        ' ' => Some((57, false)),
        '\n' => Some((28, false)),
        '\t' => Some((15, false)),
        c => ROW.iter().find_map(|&(plain, shifted, code)| {
            if c == plain {
                Some((code, false))
            } else if c == shifted {
                Some((code, true))
            } else {
                None
            }
        }),
    }
}

/// evdev key code for a core key name on a US layout. A shifted character
/// (`!`, `?`) returns its base key; the uinput backend adds Shift.
pub fn evdev_key(name: &str) -> Option<u16> {
    evdev_key_shift(name).map(|(code, _)| code)
}

/// evdev key code and whether Shift is needed.
pub fn evdev_key_shift(name: &str) -> Option<(u16, bool)> {
    let k = name.to_lowercase();
    if let Some((_, _, code)) = NAMED.iter().find(|(n, _, _)| *n == k) {
        return Some((*code, false));
    }
    if let Some(n) = function_key(&k) {
        return Some((if n <= 10 { 58 + n } else { 87 + n - 11 }, false));
    }
    let c = single_char(name)?;
    if c.is_whitespace() {
        return None;
    }
    us_char(c)
}

/// Every evdev key code the uinput device must announce.
pub fn all_evdev_keys() -> Vec<u16> {
    let mut v: Vec<u16> = NAMED.iter().map(|(_, _, c)| *c).collect();
    v.extend((1..=12u16).map(|n| evdev_key(&format!("f{n}")).unwrap()));
    v.extend((0x20u8..0x7f).filter_map(|b| us_char(b as char).map(|(c, _)| c)));
    v.extend([15, 28, KEY_LEFTSHIFT]);
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_checks() {
        assert_eq!(keysym("cmd"), Some(0xffeb));
        assert_eq!(keysym("Return"), Some(0xff0d));
        assert_eq!(keysym("f1"), Some(0xffbe));
        assert_eq!(keysym("f12"), Some(0xffc9));
        assert_eq!(keysym("a"), Some(0x61));
        assert_eq!(keysym("f13"), None);
        assert_eq!(keysym("hyper"), None);
        assert_eq!(evdev_key("f10"), Some(68));
        assert_eq!(evdev_key("f11"), Some(87));
        assert_eq!(evdev_key("f12"), Some(88));
        assert_eq!(evdev_key("a"), Some(30));
        assert_eq!(evdev_key_shift("?"), Some((53, true)));
    }
}
