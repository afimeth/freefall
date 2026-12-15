//! Keymap coverage and pure mappings of the Linux input package.
#![cfg(target_os = "linux")]

use freefall_client_core::lines::{Button, Line, parse};
use freefall_linux::input::keymap::{evdev_button, evdev_key, keysym, named_keys, unicode_keysym};
use freefall_linux::input::locate;
use freefall_linux::input::portal_rd::{Op, ops, scroll_steps};
use freefall_client_core::plan::PlannedEvent;

/// The names in the Windows `NAMED` table, read from its source so the two
/// lists cannot drift apart.
fn windows_named() -> Vec<String> {
    let src = include_str!("../../windows/src/keys.rs");
    let start = src.find("const NAMED").expect("NAMED in keys.rs");
    let block = &src[start..start + src[start..].find("];").unwrap()];
    block.split('"').skip(1).step_by(2).map(str::to_string).collect()
}

/// Every key a `press` line can carry that the Windows client accepts too:
/// the named keys, F1-F12 and every single printable ASCII character
/// (`+` separates keys, so it cannot be one).
fn accepted_keys() -> Vec<String> {
    let mut keys = windows_named();
    keys.extend((1..=12).map(|n| format!("f{n}")));
    keys.extend((0x21u8..0x7f).map(|b| (b as char).to_string()).filter(|k| k != "+"));
    keys
}

#[test]
fn every_windows_named_key_is_mapped_here_too() {
    let named = windows_named();
    assert!(named.len() >= 30, "parsed {} names", named.len());
    let here: Vec<&str> = named_keys().collect();
    for k in &named {
        assert!(here.contains(&k.as_str()), "{k} missing from the Linux keymap");
    }
}

#[test]
fn every_accepted_key_has_a_keysym_and_an_evdev_code() {
    let mut checked = 0;
    for k in accepted_keys() {
        // Through the real parser, as the brain would send it. lines.rs
        // refuses a few (`press #` reads as an element id); those never
        // reach a backend.
        let combo = format!("press {k}");
        let Ok(Line::Press { keys }) = parse(&combo) else { continue };
        checked += 1;
        let key = &keys[0];
        assert!(keysym(key).is_some(), "no keysym for {key}");
        assert!(evdev_key(key).is_some(), "no evdev code for {key}");
    }
    assert!(checked >= 33 + 12 + 90, "only {checked} keys checked");
    assert_eq!(keysym("f13"), None);
    assert_eq!(evdev_key("hyper"), None);
}

#[test]
fn named_keys_mean_what_they_mean_on_windows() {
    let cases = [
        ("cmd", 0xffeb, 125), ("win", 0xffeb, 125), ("option", 0xffe9, 56), ("alt", 0xffe9, 56),
        ("return", 0xff0d, 28), ("enter", 0xff0d, 28), ("delete", 0xff08, 14), ("forwarddelete", 0xffff, 111),
        ("ctrl", 0xffe3, 29), ("esc", 0xff1b, 1), ("space", 0x20, 57), ("pagedown", 0xff56, 109),
    ];
    for (k, sym, code) in cases {
        assert_eq!((keysym(k), evdev_key(k)), (Some(sym), Some(code)), "{k}");
    }
    assert_eq!(keysym("a"), Some(0x61));
    assert_eq!(evdev_key("a"), Some(30));
    assert_eq!(keysym("f5"), Some(0xffc2));
    assert_eq!(evdev_key("f5"), Some(63));
}

#[test]
fn unicode_keysyms() {
    assert_eq!(unicode_keysym('a'), 0x61);
    assert_eq!(unicode_keysym('Z'), 0x5a);
    assert_eq!(unicode_keysym(' '), 0x20);
    assert_eq!(unicode_keysym('~'), 0x7e);
    assert_eq!(unicode_keysym('\n'), 0xff0d);
    assert_eq!(unicode_keysym('\t'), 0xff09);
    // Latin-1 letters keep their own keysym.
    assert_eq!(unicode_keysym('ü'), 0xfc);
    assert_eq!(unicode_keysym('ö'), 0xf6);
    assert_eq!(unicode_keysym('ç'), 0xe7);
    // Turkish letters outside Latin-1 use the Unicode keysym range.
    assert_eq!(unicode_keysym('ğ'), 0x0100_011f);
    assert_eq!(unicode_keysym('ş'), 0x0100_015f);
    assert_eq!(unicode_keysym('ı'), 0x0100_0131);
    assert_eq!(unicode_keysym('İ'), 0x0100_0130);
    assert_eq!(unicode_keysym('😀'), 0x0101_f600);
    assert_eq!(keysym("ş"), Some(0x0100_015f));
}

#[test]
fn locate_across_two_outputs() {
    // A 1920x1080 output left of the origin and a 2560x1440 one at 0,0.
    let streams = [(41, [-1920.0, 0.0, 1920.0, 1080.0]), (42, [0.0, -200.0, 2560.0, 1440.0])];
    assert_eq!(locate((-1920.0, 0.0), &streams), Some((41, 0.0, 0.0)));
    assert_eq!(locate((-0.5, 1079.5), &streams), Some((41, 1919.5, 1079.5)));
    assert_eq!(locate((0.0, 0.0), &streams), Some((42, 0.0, 200.0)));
    assert_eq!(locate((2559.9, -200.0), &streams), Some((42, 2559.9, 0.0)));
    assert_eq!(locate((100.0, -150.0), &streams), Some((42, 100.0, 50.0)));
    // Outside: right of everything, below the left output, above both, NaN.
    assert_eq!(locate((2560.0, 0.0), &streams), None);
    assert_eq!(locate((-100.0, 1080.0), &streams), None);
    assert_eq!(locate((-100.0, -1.0), &streams), None);
    assert_eq!(locate((f64::NAN, 0.0), &streams), None);
    assert_eq!(locate((0.0, 0.0), &[]), None);
}

#[test]
fn buttons_axes_and_portal_ops() {
    assert_eq!(evdev_button(Button::Left), 0x110);
    assert_eq!(evdev_button(Button::Right), 0x111);
    assert_eq!(evdev_button(Button::Middle), 0x112);
    // Brain pixels: positive dy scrolls down, positive dx right; 40 px per step.
    assert_eq!(scroll_steps(0).unwrap(), 0);
    assert_eq!(scroll_steps(120).unwrap(), 3);
    assert_eq!(scroll_steps(-10).unwrap(), -1);
    assert_eq!(scroll_steps(59).unwrap(), 1);
    assert!(scroll_steps(i64::MAX).is_err());
    assert!(scroll_steps(i64::MIN).is_err());

    let streams = [(7, [0.0, 0.0, 1920.0, 1080.0]), (8, [1920.0, 0.0, 1280.0, 800.0])];
    let evs = [
        PlannedEvent::MouseMove { x: 2000.0, y: 10.0 },
        PlannedEvent::MouseDown { button: Button::Right },
        PlannedEvent::MouseUp { button: Button::Right },
        PlannedEvent::Scroll { dx: -80, dy: 200 },
        PlannedEvent::KeyDown { key: "ctrl".into() },
        PlannedEvent::KeyUp { key: "ctrl".into() },
        PlannedEvent::Unicode { text: "ğ\n".into() },
        PlannedEvent::Sleep { ms: 5 },
    ];
    assert_eq!(ops(&evs, &streams).unwrap(), vec![
        Op::Motion { stream: 8, x: 80.0, y: 10.0 },
        Op::Button { code: 0x111, pressed: true },
        Op::Button { code: 0x111, pressed: false },
        Op::Axis { axis: 0, steps: 5 },
        Op::Axis { axis: 1, steps: -2 },
        Op::Keysym { sym: 0xffe3, pressed: true },
        Op::Keysym { sym: 0xffe3, pressed: false },
        Op::Keysym { sym: 0x0100_011f, pressed: true },
        Op::Keysym { sym: 0x0100_011f, pressed: false },
        Op::Keysym { sym: 0xff0d, pressed: true },
        Op::Keysym { sym: 0xff0d, pressed: false },
        Op::Sleep { ms: 5 },
    ]);
    // A bad event anywhere refuses the whole batch.
    assert!(ops(&[PlannedEvent::KeyDown { key: "a".into() }, PlannedEvent::MouseMove { x: 5000.0, y: 0.0 }], &streams).is_err());
    assert!(ops(&[PlannedEvent::KeyDown { key: "hyper".into() }], &streams).is_err());
    assert!(ops(&[PlannedEvent::Unicode { text: "a\u{7}".into() }], &streams).is_err());
}

#[test]
fn remote_desktop_keeps_its_token_unless_the_portal_said_no() {
    use freefall_linux::input::portal_rd::{SetupError, before_start};
    // The portal is not up yet at login: a D-Bus error never used the token.
    let e = before_start("connect", false, "org.freedesktop.portal.Desktop was not provided");
    assert!(!e.drop_token);
    assert!(e.msg.starts_with("remote desktop portal: connect: "));
    // A portal response (cancelled, refused) refuses it.
    assert!(before_start("SelectDevices", true, "cancelled").drop_token);
    // After Start the old token is used up.
    assert!(SetupError::from("drive input needs both keyboard and pointer access".to_string()).drop_token);
}
