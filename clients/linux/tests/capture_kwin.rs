//! KWin reply parsing, target choice and the Private-mode owner re-check.
#![cfg(target_os = "linux")]

use std::collections::HashMap;

use freefall_client_core::privacy::TargetBinding;
use freefall_linux::capture::kwin::{self, KwinWindow};
use zbus::zvariant::{OwnedValue, Value};

/// The real `getWindowInfo` reply from msi (`busctl --json=short`), a Konsole window.
const MSI_REPLY: &str = include_str!("fixtures/kwin_window_info_msi.json");

fn to_value(sig: &str, data: &serde_json::Value) -> OwnedValue {
    match sig {
        "s" => OwnedValue::try_from(Value::from(data.as_str().unwrap().to_string())).unwrap(),
        "b" => OwnedValue::from(data.as_bool().unwrap()),
        "i" => OwnedValue::from(data.as_i64().unwrap() as i32),
        "d" => OwnedValue::from(data.as_f64().unwrap()),
        "as" => {
            let v: Vec<String> = data.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
            OwnedValue::try_from(Value::from(v)).unwrap()
        }
        other => panic!("fixture type {other}"),
    }
}

fn fixture() -> HashMap<String, OwnedValue> {
    let v: serde_json::Value = serde_json::from_str(MSI_REPLY).unwrap();
    assert_eq!(v["type"], "a{sv}");
    v["data"][0]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, e)| (k.clone(), to_value(e["type"].as_str().unwrap(), &e["data"])))
        .collect()
}

#[test]
fn parses_the_real_msi_reply() {
    let w = kwin::parse_window_info(&fixture()).expect("parses");
    assert_eq!(w.uuid, "{a9d6ce7f-1a54-4094-a1d2-1a1feb3f519b}");
    assert_eq!(w.pid, 2339646);
    assert_eq!(w.rect, [0.0, 52.0, 1920.0, 1028.0]);
    assert!(w.minimized);
    assert!(!w.exclude_from_capture);
    assert_eq!(w.desktop_file, "org.kde.konsole");
    assert_eq!(w.resource_class, "org.kde.konsole");
    assert_eq!(w.app_id(), "org.kde.konsole");
    assert_eq!(w.desktops, vec!["d3c7be93-d24b-4b57-a288-7c469a2ab14a".to_string()]);
    assert!(w.on_desktop(Some("d3c7be93-d24b-4b57-a288-7c469a2ab14a")));
    assert!(!w.on_desktop(Some("other")));
    assert!(w.on_desktop(None));
}

#[test]
fn unknown_window_and_missing_fields_give_none() {
    // KWin answers an unknown uuid with an empty dict.
    assert_eq!(kwin::parse_window_info(&HashMap::new()), None);
    let mut m = fixture();
    m.remove("pid");
    assert_eq!(kwin::parse_window_info(&m), None);
    let mut m = fixture();
    m.insert("pid".into(), OwnedValue::from(0i32));
    assert_eq!(kwin::parse_window_info(&m), None, "pid 0 is not a process");
    let mut m = fixture();
    m.remove("width");
    assert_eq!(kwin::parse_window_info(&m), None);
    let mut m = fixture();
    m.insert("excludeFromCapture".into(), OwnedValue::from(true));
    assert!(kwin::parse_window_info(&m).unwrap().exclude_from_capture);
}

#[test]
fn match_ids_to_uuids() {
    assert_eq!(kwin::uuid_from_match_id("0_{91dc3ab5-285d-4c3a-961e-172269a9c396}"), Some("{91dc3ab5-285d-4c3a-961e-172269a9c396}"));
    assert_eq!(kwin::uuid_from_match_id("nonsense"), None);
    assert_eq!(kwin::uuid_from_match_id("0_abc"), None);
}

fn win(pid: u32, desktop_file: &str, caption: &str) -> KwinWindow {
    KwinWindow {
        uuid: format!("{{{pid}-{caption}}}"),
        pid,
        rect: [0.0, 0.0, 100.0, 100.0],
        minimized: false,
        exclude_from_capture: false,
        desktop_file: desktop_file.into(),
        resource_class: desktop_file.into(),
        caption: caption.into(),
        desktops: vec![],
    }
}

#[test]
fn target_needs_exactly_one_pid() {
    let kate = win(10, "org.kde.kate", "notes.txt — Kate");
    let kate2 = win(10, "org.kde.kate", "todo.txt — Kate");
    let konsole = win(20, "org.kde.konsole", "kate.txt — Konsole");
    assert_eq!(kwin::pick_target_pid(&[kate.clone(), kate2.clone(), konsole.clone()], "Kate"), Ok(10), "app id beats caption");
    assert_eq!(kwin::pick_target_pid(std::slice::from_ref(&konsole), "kate"), Ok(20), "caption match when nothing else");
    let other_kate = win(30, "org.kde.kate", "x — Kate");
    let e = kwin::pick_target_pid(&[kate, other_kate], "kate").unwrap_err();
    assert!(e.contains("2 processes"), "{e}");
    assert!(kwin::pick_target_pid(&[konsole], "dolphin").is_err());
    assert!(kwin::pick_target_pid(&[], "kate").is_err());
    assert!(kwin::pick_target_pid(&[win(1, "a", "b")], "  ").is_err());
}

const B: TargetBinding = TargetBinding { pid: 10, start_time: 5000 };

#[test]
fn owner_recheck() {
    let w = win(10, "org.kde.kate", "Kate");
    let alive = |pid: u32| (pid == 10).then_some(5000);
    assert_eq!(kwin::owner_check(Some(&w), B, &alive), Some(B));
    assert_eq!(kwin::owner_check(None, B, &alive), None, "window gone");
    assert_eq!(kwin::owner_check(Some(&w), B, &|_| None), None, "pid gone");
    assert_eq!(kwin::owner_check(Some(&w), B, &|_| Some(5001)), None, "start time changed (pid reused)");
    let other = win(11, "org.kde.kate", "Kate");
    assert_eq!(kwin::owner_check(Some(&other), B, &|_| Some(5000)), None, "uuid now owned by another pid");
}

#[test]
fn open_activates_the_app_window_not_a_caption_match() {
    let rows = vec![
        ("0_{a}".to_string(), win(10, "org.kde.kate", "kcalc notes — Kate")),
        ("0_{b}".to_string(), win(20, "org.kde.kcalc", "KCalc")),
    ];
    assert_eq!(kwin::pick_activation(&rows, "KCalc"), Some("0_{b}"));
    assert_eq!(kwin::pick_activation(&rows, "kate"), Some("0_{a}"));
    assert_eq!(kwin::pick_activation(&rows[..1], "KCalc"), None);
    assert_eq!(kwin::pick_activation(&[], "KCalc"), None);
}
