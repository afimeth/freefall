//! Desktop-file matching on a temp XDG dir, and uinput event encoding
//! without opening /dev/uinput.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};

use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_linux::input::launch::find_desktop;
use freefall_linux::input::uinput::{
    EV_ABS, EV_KEY, EV_REL, EV_SYN, RawEvent, Step, abs_max, encode, events, union_from_kscreen_json,
};

fn desktop(dir: &Path, rel: &str, body: &str) {
    let p = dir.join("applications").join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ff-input-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

#[test]
fn find_desktop_one_none_ambiguous_shadowed_hidden() {
    let home = tmp("xdg-home");
    let sys = tmp("xdg-sys");
    desktop(&sys, "org.kde.kate.desktop", "[Desktop Entry]\nType=Application\nName=Kate\nName[tr]=Kate\nGenericName=Advanced Text Editor\nExec=kate %U\n");
    desktop(&sys, "org.kde.kwrite.desktop", "[Desktop Entry]\nType=Application\nName=KWrite\nGenericName=Text Editor\nExec=kwrite %U\n");
    desktop(&sys, "gedit.desktop", "[Desktop Entry]\nType=Application\nName=Gedit\nGenericName=Text Editor\nExec=gedit\n");
    desktop(&sys, "kde/dolphin.desktop", "[Desktop Entry]\nType=Application\nName=Dolphin\nName[tr]=Dosya Yöneticisi\nExec=dolphin\n");
    desktop(&sys, "secret.desktop", "[Desktop Entry]\nType=Application\nName=Secret\nHidden=true\nExec=x\n");
    desktop(&sys, "link.desktop", "[Desktop Entry]\nType=Link\nName=Linky\nURL=http://x\n");
    // A user file shadows the system one with the same id and hides it.
    desktop(&sys, "firefox.desktop", "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox\n");
    desktop(&home, "firefox.desktop", "[Desktop Entry]\nType=Application\nName=Firefox\nHidden=true\n");
    // Keys outside [Desktop Entry] don't count.
    desktop(&sys, "multi.desktop", "[Desktop Entry]\nType=Application\nName=Multi\nExec=m\n[Desktop Action new]\nName=Kate\n");
    let dirs = vec![home.clone(), sys.clone()];

    let one = |n: &str| find_desktop(n, &dirs).map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
    assert_eq!(one("kate").unwrap(), "org.kde.kate.desktop");
    assert_eq!(one("KATE").unwrap(), "org.kde.kate.desktop");
    assert_eq!(one("advanced text editor").unwrap(), "org.kde.kate.desktop");
    assert_eq!(one("org.kde.kate").unwrap(), "org.kde.kate.desktop");
    assert_eq!(one("org.kde.kate.desktop").unwrap(), "org.kde.kate.desktop");
    assert_eq!(one("dosya yöneticisi").unwrap(), "dolphin.desktop");
    assert_eq!(one("kde-dolphin").unwrap(), "dolphin.desktop", "id of a file in a subdir");

    for none in ["nothing", "secret", "linky", "firefox", "", "  "] {
        let e = find_desktop(none, &dirs).unwrap_err();
        assert!(e.starts_with("open_not_found"), "{none}: {e}");
    }
    let amb = find_desktop("text editor", &dirs).unwrap_err();
    assert!(amb.starts_with("open_not_found") && amb.contains("2 installed apps"), "{amb}");
    // A shell line is only ever a name to look up.
    assert!(find_desktop("kate; rm -rf ~", &dirs).is_err());

    fs::remove_dir_all(&home).unwrap();
    fs::remove_dir_all(&sys).unwrap();
}

#[test]
fn launcher_matches_the_core_launcher_type() {
    let _f: fn(&str) -> Result<&'static str, String> = freefall_linux::input::launch::open_app;
}

fn evs(steps: &[Step]) -> Vec<(u16, u16, i32)> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::Event(RawEvent { kind, code, value }) => Some((*kind, *code, *value)),
            Step::Sleep(_) => None,
        })
        .collect()
}

#[test]
fn uinput_event_encoding() {
    let bounds = [-1920.0, 0.0, 3840.0, 1080.0];
    assert_eq!(abs_max(3840.0), 3839);
    let s = events(
        &[
            PlannedEvent::MouseMove { x: 0.5, y: 540.2 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Scroll { dx: 40, dy: 80 },
            PlannedEvent::Sleep { ms: 3 },
        ],
        bounds,
    )
    .unwrap();
    assert_eq!(evs(&s), vec![
        (EV_ABS, 0, 1920), (EV_ABS, 1, 540), (EV_SYN, 0, 0),
        (EV_KEY, 0x110, 1), (EV_SYN, 0, 0),
        (EV_KEY, 0x110, 0), (EV_SYN, 0, 0),
        (EV_REL, 8, -2), (EV_REL, 6, 1), (EV_SYN, 0, 0),
    ]);
    assert_eq!(s.last(), Some(&Step::Sleep(3)));

    // "A!" types with Shift; ctrl+a is two key downs and ups.
    let s = events(&[PlannedEvent::Unicode { text: "A!".into() }], bounds).unwrap();
    assert_eq!(evs(&s), vec![
        (EV_KEY, 42, 1), (EV_KEY, 30, 1), (EV_SYN, 0, 0), (EV_KEY, 30, 0), (EV_KEY, 42, 0), (EV_SYN, 0, 0),
        (EV_KEY, 42, 1), (EV_KEY, 2, 1), (EV_SYN, 0, 0), (EV_KEY, 2, 0), (EV_KEY, 42, 0), (EV_SYN, 0, 0),
    ]);
    let s = events(&[PlannedEvent::KeyDown { key: "ctrl".into() }, PlannedEvent::KeyUp { key: "ctrl".into() }], bounds).unwrap();
    assert_eq!(evs(&s), vec![(EV_KEY, 29, 1), (EV_SYN, 0, 0), (EV_KEY, 29, 0), (EV_SYN, 0, 0)]);

    // Not ASCII, outside the displays, unknown key: refused, nothing encoded.
    let e = events(&[PlannedEvent::Unicode { text: "ğ".into() }], bounds).unwrap_err();
    assert_eq!(e, "bad_command: unicode needs the portal backend");
    assert!(events(&[PlannedEvent::MouseMove { x: 1920.0, y: 0.0 }], bounds).is_err());
    assert!(events(&[PlannedEvent::MouseMove { x: 0.0, y: -0.5 }], bounds).is_err());
    assert!(events(&[PlannedEvent::KeyDown { key: "hyper".into() }], bounds).is_err());

    // struct input_event bytes: timeval (zero), type, code, value.
    let b = encode(&RawEvent { kind: EV_KEY, code: 0x110, value: 1 });
    let tv = std::mem::size_of::<libc::timeval>();
    assert_eq!(b.len(), tv + 8);
    assert!(b[..tv].iter().all(|x| *x == 0));
    assert_eq!(&b[tv..tv + 2], &1u16.to_ne_bytes());
    assert_eq!(&b[tv + 2..tv + 4], &0x110u16.to_ne_bytes());
    assert_eq!(&b[tv + 4..], &1i32.to_ne_bytes());
}

#[test]
fn display_union_from_kscreen() {
    let json = r#"{"outputs":[
        {"name":"eDP-1","enabled":true,"connected":true,"pos":{"x":0,"y":0},"size":{"width":2880,"height":1800},"scale":1.5,"rotation":1},
        {"name":"DP-1","enabled":true,"connected":true,"pos":{"x":-1080,"y":-200},"size":{"width":1920,"height":1080},"scale":1,"rotation":2},
        {"name":"HDMI-1","enabled":false,"connected":true,"pos":{"x":9000,"y":0},"size":{"width":1920,"height":1080},"scale":1,"rotation":1}
    ]}"#;
    assert_eq!(union_from_kscreen_json(json).unwrap(), [-1080.0, -200.0, 3000.0, 1920.0]);
    assert!(union_from_kscreen_json(r#"{"outputs":[]}"#).is_err());
    assert!(union_from_kscreen_json("").is_err());
}
