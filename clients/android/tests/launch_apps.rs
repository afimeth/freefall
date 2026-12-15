use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{self, Device, Shared};
use freefall_android::launch;
use freefall_client_core::privacy::TargetBinding;

type Calls = Arc<Mutex<Vec<Vec<String>>>>;
type Runner = Box<dyn Fn(&[String]) -> Result<Vec<u8>, String> + Send + Sync>;

struct Fake {
    calls: Calls,
    f: Runner,
}

impl AdbRunner for Fake {
    fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        (self.f)(args)
    }
}

fn shell_cmd(args: &[String]) -> Option<&str> {
    if args.get(2).map(String::as_str) == Some("shell") {
        args.get(3).map(String::as_str)
    } else {
        None
    }
}

fn unlocked_focus(focus: &str) -> String {
    format!("  mCurrentFocus=Window{{a1 u0 {focus}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n")
}

fn fake_device(
    serial: &str,
    policy: Policy,
    f: impl Fn(&str) -> Result<Vec<u8>, String> + Send + Sync + 'static,
) -> (Arc<Device>, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(Fake {
        calls: calls.clone(),
        f: Box::new(move |args: &[String]| {
            if let Some(cmd) = shell_cmd(args) {
                f(cmd)
            } else {
                Ok(Vec::new())
            }
        }),
    });
    let cfg = DeviceConfig {
        serial: serial.into(),
        policy,
        scrcpy_server: "/usr/share/scrcpy/scrcpy-server".into(),
        scrcpy_version: "5.1".into(),
        ..DeviceConfig::default()
    };
    let dev = Arc::new(Device {
        name: "test".into(),
        cfg,
        adb: Adb::with_runner(serial, runner),
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared {
            size: (640, 800),
            focus: Some("com.android.launcher3/.Launcher".into()),
            ..Shared::default()
        }),
        boot_id: "boot".into(),
    });
    (dev, calls)
}

fn shells(calls: &Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|a| shell_cmd(a).map(str::to_string))
        .collect()
}

#[test]
fn opens_an_exact_package_from_the_thread_local_device() {
    let (dev, calls) = fake_device("launch-exact", Policy::Playground, |cmd| {
        if cmd == "dumpsys window" {
            return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
        }
        if cmd == "pm path com.example.app" {
            return Ok(b"package:/data/app/base.apk\n".to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            return Ok(b"priority=0 preferredOrder=0\ncom.example.app/.MainActivity\n".to_vec());
        }
        if cmd.starts_with("am start") {
            return Ok(b"Starting: Intent { cmp=com.example.app/.MainActivity }\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("com.example.app"), Ok("am-start"));
    let cmds = shells(&calls);
    assert!(cmds.iter().any(|c| c == "pm path com.example.app"), "{cmds:?}");
    assert!(
        cmds.iter().any(|c| c.starts_with("cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER com.example.app")),
        "{cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| {
            c.contains("am start -n com.example.app/.MainActivity")
                && c.contains("-a android.intent.action.MAIN")
                && c.contains("-c android.intent.category.LAUNCHER")
                && c.contains("-f 0x10200000")
        }),
        "{cmds:?}"
    );
}

#[test]
fn a_fresh_thread_has_no_current_device() {
    let err = std::thread::spawn(|| launch::open_app("Settings")).join().unwrap().unwrap_err();
    assert_eq!(err, "no_current_device");
}

#[test]
fn english_alias_picks_the_first_installed_candidate() {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let calls_holder = calls.clone();
    let runner = Arc::new(Fake {
        calls: calls_holder,
        f: Box::new(|args: &[String]| {
            if let Some(cmd) = shell_cmd(args) {
                if cmd == "dumpsys window" {
                    return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
                }
                if cmd == "pm path com.google.android.calculator" {
                    return Err("package not found".into());
                }
                if cmd == "pm path com.android.calculator2" {
                    return Ok(b"package:/system/app/Calculator2/Calculator2.apk\n".to_vec());
                }
                if cmd.starts_with("cmd package resolve-activity") {
                    return Ok(b"com.android.calculator2/.Calculator\n".to_vec());
                }
                if cmd.starts_with("am start") {
                    return Ok(b"Starting: Intent\n".to_vec());
                }
            }
            Ok(Vec::new())
        }),
    });
    let cfg = DeviceConfig {
        serial: "launch-alias".into(),
        policy: Policy::Harmless,
        open_allow: vec!["com.android.calculator2".into()],
        scrcpy_server: "/usr/share/scrcpy/scrcpy-server".into(),
        scrcpy_version: "5.1".into(),
        ..DeviceConfig::default()
    };
    let dev = Arc::new(Device {
        name: "test".into(),
        cfg,
        adb: Adb::with_runner("launch-alias", runner),
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared::default()),
        boot_id: "boot".into(),
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("calculator"), Ok("am-start"));
    let cmds = shells(&calls);
    let am = cmds.iter().find(|c| c.starts_with("am start")).unwrap();
    assert!(am.contains("com.android.calculator2/.Calculator"), "{am}");
    assert!(cmds.iter().any(|c| c == "pm path com.google.android.calculator"));
}

#[test]
fn scrcpy_label_cache_resolves_turkish_labels_and_is_used_once() {
    let apps = "* Ayarlar                        com.android.settings\n\
                * Hesap Makinesi                 com.android.calculator2\n\
                - Kamera Deliği İndirme İlerlemesi\n\
                                                 eu.hxreborn.phdp\n";
    let apps = apps.to_string();
    let (dev, calls) = fake_device("launch-labels", Policy::Playground, move |cmd| {
        if cmd == "dumpsys window" {
            return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
        }
        if cmd.starts_with("pm path ") {
            return Err("not found".into());
        }
        if cmd.contains("list_apps=true") {
            return Ok(apps.as_bytes().to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            if cmd.ends_with("com.android.settings") {
                return Ok(b"com.android.settings/.Settings\n".to_vec());
            }
            if cmd.ends_with("com.android.calculator2") {
                return Ok(b"com.android.calculator2/.Calculator\n".to_vec());
            }
            if cmd.ends_with("eu.hxreborn.phdp") {
                return Ok(b"eu.hxreborn.phdp/.MainActivity\n".to_vec());
            }
        }
        if cmd.starts_with("am start") {
            return Ok(b"Starting: Intent\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("Ayarlar"), Ok("am-start"));
    assert_eq!(launch::open_app("hesap makinesi"), Ok("am-start"));
    assert_eq!(launch::open_app("kamera deligi"), Ok("am-start"));
    let cmds = shells(&calls);
    assert_eq!(cmds.iter().filter(|c| c.contains("list_apps=true")).count(), 1, "{cmds:?}");
    let starts: Vec<&String> = cmds.iter().filter(|c| c.starts_with("am start")).collect();
    assert_eq!(starts.len(), 3, "{starts:?}");
    assert!(starts[0].contains("com.android.settings/.Settings"));
    assert!(starts[1].contains("com.android.calculator2/.Calculator"));
    assert!(starts[2].contains("eu.hxreborn.phdp/.MainActivity"));
    // list_apps pushes the server jar once per device.
    let pushes = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.get(2).map(String::as_str) == Some("push"))
        .count();
    assert_eq!(pushes, 1);
}

#[test]
fn ambiguous_and_unknown_labels_are_refused_before_launching() {
    let apps = "* Calculator  a.b\n* Calc Plus  c.d\n".to_string();
    let (dev, calls) = fake_device("launch-ambiguous", Policy::Playground, move |cmd| {
        if cmd.starts_with("pm path ") {
            return Err("not found".into());
        }
        if cmd.contains("list_apps=true") {
            return Ok(apps.as_bytes().to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("calc"), Err("ambiguous_app: Calculator, Calc Plus".into()));
    assert_eq!(launch::open_app("missing"), Err("app_not_found".into()));
    let cmds = shells(&calls);
    assert!(!cmds.iter().any(|c| c.starts_with("am start")), "{cmds:?}");
}

#[test]
fn already_front_app_is_a_noop() {
    let (dev, calls) = fake_device("launch-noop", Policy::Playground, |cmd| {
        if cmd == "dumpsys window" {
            return Ok(unlocked_focus("com.android.settings/.Settings").into_bytes());
        }
        if cmd == "pm path com.android.settings" {
            return Ok(b"package:/system/app/Settings/Settings.apk\n".to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            return Ok(b"com.android.settings/.Settings\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("Settings"), Ok("noop"));
    let cmds = shells(&calls);
    assert!(
        !cmds.iter().any(|c| c.starts_with("am start") || c.contains("list_apps=true")),
        "{cmds:?}"
    );
}

#[test]
fn launch_runs_policy_keyguard_and_deny_list_checks() {
    // Deny-list package, even in playground.
    let (dev, calls) = fake_device("launch-deny", Policy::Playground, |cmd| {
        if cmd == "dumpsys window" {
            return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
        }
        if cmd == "pm path com.whatsapp" {
            return Ok(b"package:/data/app/whatsapp.apk\n".to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            return Ok(b"com.whatsapp/.Main\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("com.whatsapp"), Err("deny_package: com.whatsapp".into()));
    assert!(!shells(&calls).iter().any(|c| c.starts_with("am start")));

    // Locked device refuses opening settings.
    let (dev, calls) = fake_device("launch-locked", Policy::Playground, |cmd| {
        if cmd == "dumpsys window" {
            return Ok(b"mCurrentFocus=Window{a u0 com.android.launcher3/.Launcher}\nmShowingLockscreen=true\n".to_vec());
        }
        if cmd == "pm path com.android.settings" {
            return Ok(b"package:/system/app/Settings.apk\n".to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            return Ok(b"com.android.settings/.Settings\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(launch::open_app("Settings"), Err("keyguard_refused".into()));
    assert!(!shells(&calls).iter().any(|c| c.starts_with("am start")));

    // Harmless policy refuses a package not on open_allow.
    let (dev, calls) = fake_device("launch-harmless", Policy::Harmless, |cmd| {
        if cmd == "dumpsys window" {
            return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
        }
        if cmd == "pm path com.android.settings" {
            return Ok(b"package:/system/app/Settings.apk\n".to_vec());
        }
        if cmd.starts_with("cmd package resolve-activity") {
            return Ok(b"com.android.settings/.Settings\n".to_vec());
        }
        Ok(Vec::new())
    });
    device::set_current(dev);
    assert_eq!(
        launch::open_app("Settings"),
        Err("policy_refused: package not in open_allow".into())
    );
    assert!(!shells(&calls).iter().any(|c| c.starts_with("am start")));
}

#[test]
fn observe_and_nav_only_refuse_open_before_any_device_work() {
    for (serial, policy, expected) in [
        ("launch-observe", Policy::Observe, "policy_refused: observe-only device"),
        (
            "launch-navonly",
            Policy::NavOnly,
            "policy_refused: nav-only allows only HOME and BACK",
        ),
    ] {
        let (dev, calls) = fake_device(serial, policy, |_| panic!("open must not touch the device"));
        device::set_current(dev);
        assert_eq!(launch::open_app("Settings"), Err(expected.to_string()), "{serial}");
        assert!(calls.lock().unwrap().is_empty(), "{serial}: {:?}", calls.lock().unwrap());
    }
}

#[test]
fn alias_names_resolve_to_their_own_packages_not_the_play_store() {
    for (name, pkg) in [
        ("camera", "com.android.camera2"),
        ("gallery", "com.google.android.apps.photos"),
        ("youtube", "com.google.android.youtube"),
        ("smarttube", "org.smarttube.stable"),
    ] {
        let pkg_owned = pkg.to_string();
        let (dev, calls) = fake_device(&format!("launch-alias-{name}"), Policy::Playground, move |cmd| {
            if cmd == "dumpsys window" {
                return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
            }
            if cmd.starts_with("pm path ") {
                if cmd == format!("pm path {pkg_owned}") {
                    return Ok(format!("package:/data/app/{pkg_owned}.apk\n").into_bytes());
                }
                return Err("not found".into());
            }
            if cmd.starts_with("cmd package resolve-activity") {
                return Ok(format!("{pkg_owned}/.Main\n").into_bytes());
            }
            if cmd.starts_with("am start") {
                return Ok(b"Starting: Intent\n".to_vec());
            }
            Ok(Vec::new())
        });
        device::set_current(dev);
        assert_eq!(launch::open_app(name), Ok("am-start"), "{name}");
        let cmds = shells(&calls);
        assert!(
            !cmds.iter().any(|c| c.contains("com.android.vending")),
            "{name} resolved to the Play Store: {cmds:?}"
        );
        assert!(cmds.iter().any(|c| c == &format!("pm path {pkg}")), "{name}: {cmds:?}");
        let am = cmds.iter().find(|c| c.starts_with("am start")).unwrap();
        assert!(am.contains(&format!("{pkg}/.Main")), "{name}: {am}");
    }
}

#[test]
fn no_random_event_injector_is_used_anywhere_in_the_crate() {
    let forbidden = concat!("mon", "key");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for dir in ["src", "examples"] {
        let path = root.join(dir);
        let Ok(entries) = std::fs::read_dir(&path) else { continue };
        for entry in entries {
            let entry = entry.unwrap();
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(
                !text.to_ascii_lowercase().contains(forbidden),
                "{} contains the forbidden random-event injector",
                p.display()
            );
        }
    }
}
