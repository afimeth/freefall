//! Freefall key names to Android keycodes and meta states.
//!
//! Key names are matched case-insensitively. Modifier names carry the
//! `META_*_ON` bit that belongs in the key event's metastate.

/// Android key event meta state bits.
pub mod meta {
    /// `META_SHIFT_ON`
    pub const SHIFT: u32 = 0x0000_0001;
    /// `META_ALT_ON`
    pub const ALT: u32 = 0x0000_0002;
    /// `META_CTRL_ON`
    pub const CTRL: u32 = 0x0000_1000;
    /// `META_META_ON`
    pub const META: u32 = 0x0001_0000;
}

pub const BACK: u32 = 4;
pub const HOME: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: u32,
    /// The meta bit this key contributes while held (0 for ordinary keys).
    pub meta: u32,
    pub modifier: bool,
}

impl Key {
    const fn plain(code: u32) -> Key {
        Key { code, meta: 0, modifier: false }
    }
    const fn modifier(code: u32, meta: u32) -> Key {
        Key { code, meta, modifier: true }
    }
    const fn shifted(code: u32, meta: u32) -> Key {
        Key { code, meta, modifier: false }
    }
}

/// Map one Freefall key name to an Android keycode and its modifier bit.
pub fn lookup(name: &str) -> Option<Key> {
    let n = name.trim().to_ascii_lowercase();
    let k = match n.as_str() {
        "escape" | "esc" | "back" => Key::plain(BACK),
        "home" => Key::plain(HOME),
        "return" | "enter" => Key::plain(66),
        "delete" | "del" | "backspace" => Key::plain(67),
        "forwarddelete" | "forward_delete" | "forward-delete" => Key::plain(112),
        "tab" => Key::plain(61),
        "space" | " " => Key::plain(62),
        "up" | "arrowup" | "arrow_up" => Key::plain(19),
        "down" | "arrowdown" | "arrow_down" => Key::plain(20),
        "left" | "arrowleft" | "arrow_left" => Key::plain(21),
        "right" | "arrowright" | "arrow_right" => Key::plain(22),
        "pageup" | "page_up" | "page-up" => Key::plain(92),
        "pagedown" | "page_down" | "page-down" => Key::plain(93),
        "end" => Key::plain(123),
        "volumeup" | "volume_up" | "volume-up" => Key::plain(24),
        "volumedown" | "volume_down" | "volume-down" => Key::plain(25),
        "mute" => Key::plain(164),
        "shift" => Key::modifier(59, meta::SHIFT),
        "control" | "ctrl" => Key::modifier(113, meta::CTRL),
        "option" | "alt" => Key::modifier(57, meta::ALT),
        "cmd" | "command" | "meta" | "super" => Key::modifier(117, meta::META),
        "," | "comma" => Key::plain(55),
        "." | "period" => Key::plain(56),
        "@" | "at" => Key::plain(77),
        "-" | "minus" => Key::plain(69),
        "+" | "plus" => Key::plain(81),
        "=" | "equals" => Key::plain(70),
        "*" | "asterisk" => Key::plain(17),
        "/" | "slash" => Key::plain(76),
        "`" | "grave" => Key::plain(68),
        "\\" | "backslash" => Key::plain(73),
        ";" | "semicolon" => Key::plain(74),
        "'" | "apostrophe" => Key::plain(75),
        "[" | "leftbracket" | "left_bracket" => Key::plain(71),
        "]" | "rightbracket" | "right_bracket" => Key::plain(72),
        "#" | "pound" => Key::plain(18),
        "!" | "exclamation" => Key::shifted(8, meta::SHIFT),
        "\"" | "quote" | "doublequote" => Key::shifted(75, meta::SHIFT),
        "$" | "dollar" => Key::shifted(11, meta::SHIFT),
        "%" | "percent" => Key::shifted(12, meta::SHIFT),
        "^" | "caret" => Key::shifted(13, meta::SHIFT),
        "&" | "ampersand" => Key::shifted(14, meta::SHIFT),
        "(" | "parenleft" => Key::shifted(15, meta::SHIFT),
        ")" | "parenright" => Key::shifted(16, meta::SHIFT),
        "_" | "underscore" => Key::shifted(69, meta::SHIFT),
        "{" | "braceleft" => Key::shifted(71, meta::SHIFT),
        "}" | "braceright" => Key::shifted(72, meta::SHIFT),
        "|" | "bar" => Key::shifted(73, meta::SHIFT),
        ":" | "colon" => Key::shifted(74, meta::SHIFT),
        "<" | "less" => Key::shifted(55, meta::SHIFT),
        ">" | "greater" => Key::shifted(56, meta::SHIFT),
        "?" | "question" => Key::shifted(76, meta::SHIFT),
        "~" | "tilde" | "asciitilde" => Key::shifted(68, meta::SHIFT),
        s if s.len() == 1 => {
            let c = s.as_bytes()[0];
            if c.is_ascii_lowercase() {
                Key::plain(29 + (c - b'a') as u32)
            } else if c.is_ascii_digit() {
                Key::plain(7 + (c - b'0') as u32)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(k)
}

/// `lookup` with the standard refusal.
pub fn require(name: &str) -> Result<Key, String> {
    lookup(name).ok_or_else(|| "unknown_key".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_named_keys() {
        assert_eq!(lookup("escape"), Some(Key::plain(4)));
        assert_eq!(lookup("back"), Some(Key::plain(4)));
        assert_eq!(lookup("home"), Some(Key::plain(3)));
        assert_eq!(lookup("return"), Some(Key::plain(66)));
        assert_eq!(lookup("enter"), Some(Key::plain(66)));
        assert_eq!(lookup("delete"), Some(Key::plain(67)));
        assert_eq!(lookup("backspace"), Some(Key::plain(67)));
        assert_eq!(lookup("forwarddelete"), Some(Key::plain(112)));
        assert_eq!(lookup("tab"), Some(Key::plain(61)));
        assert_eq!(lookup("space"), Some(Key::plain(62)));
        assert_eq!(lookup("up"), Some(Key::plain(19)));
        assert_eq!(lookup("down"), Some(Key::plain(20)));
        assert_eq!(lookup("left"), Some(Key::plain(21)));
        assert_eq!(lookup("right"), Some(Key::plain(22)));
        assert_eq!(lookup("pageup"), Some(Key::plain(92)));
        assert_eq!(lookup("pagedown"), Some(Key::plain(93)));
        assert_eq!(lookup("end"), Some(Key::plain(123)));
        assert_eq!(lookup("volumeup"), Some(Key::plain(24)));
        assert_eq!(lookup("volumedown"), Some(Key::plain(25)));
        assert_eq!(lookup("mute"), Some(Key::plain(164)));
    }

    #[test]
    fn maps_letters_digits_punctuation_and_modifiers() {
        assert_eq!(lookup("a").unwrap().code, 29);
        assert_eq!(lookup("z").unwrap().code, 54);
        assert_eq!(lookup("T").unwrap().code, 48);
        assert_eq!(lookup("0").unwrap().code, 7);
        assert_eq!(lookup("9").unwrap().code, 16);
        assert_eq!(lookup("shift"), Some(Key::modifier(59, meta::SHIFT)));
        assert_eq!(lookup("control"), Some(Key::modifier(113, meta::CTRL)));
        assert_eq!(lookup("option"), Some(Key::modifier(57, meta::ALT)));
        assert_eq!(lookup("alt"), Some(Key::modifier(57, meta::ALT)));
        assert_eq!(lookup("cmd"), Some(Key::modifier(117, meta::META)));
        for (name, code) in [(",", 55), (".", 56), ("@", 77), ("-", 69), ("+", 81), ("=", 70), ("*", 17), ("/", 76), ("`", 68), ("\\", 73), (";", 74), ("'", 75), ("[", 71), ("]", 72)] {
            assert_eq!(lookup(name).unwrap().code, code, "{name}");
        }
        let bang = lookup("!").unwrap();
        assert_eq!((bang.code, bang.meta, bang.modifier), (8, meta::SHIFT, false));
        let question = lookup("?").unwrap();
        assert_eq!((question.code, question.meta, question.modifier), (76, meta::SHIFT, false));
        assert_eq!(lookup("f13"), None);
        assert_eq!(require("nope"), Err("unknown_key".into()));
    }
}
