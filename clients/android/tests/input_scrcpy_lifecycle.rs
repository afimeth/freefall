use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{Device, Shared};
use freefall_android::scrcpy;
use freefall_client_core::privacy::TargetBinding;

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Noop;

impl AdbRunner for Noop {
    fn run(&self, _args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

fn device(serial: &str) -> Device {
    Device {
        name: "test".into(),
        cfg: DeviceConfig {
            serial: serial.into(),
            policy: Policy::Playground,
            ..DeviceConfig::default()
        },
        adb: Adb::with_runner(serial, Arc::new(Noop)),
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared::default()),
        boot_id: "boot".into(),
    }
}

struct Counting {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl AdbRunner for Counting {
    fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        Ok(Vec::new())
    }
}

fn counting_device(serial: &str, version: &str) -> (Device, Arc<Mutex<Vec<Vec<String>>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let dev = Device {
        name: "test".into(),
        cfg: DeviceConfig {
            serial: serial.into(),
            policy: Policy::Playground,
            scrcpy_version: version.into(),
            ..DeviceConfig::default()
        },
        adb: Adb::with_runner(serial, Arc::new(Counting { calls: calls.clone() })),
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared::default()),
        boot_id: "boot".into(),
    };
    (dev, calls)
}

#[test]
fn startup_failure_retries_once_then_falls_back_to_adb_input() {
    let _guard = TEST_LOCK.lock().unwrap();
    let (dev, calls) = counting_device("scrcpy-startup-fallback", "5.1");
    let msg = scrcpy::ControlMessage::Text("x".into());
    assert_eq!(scrcpy::send(&dev, &msg), Ok(false));
    assert!(scrcpy::is_fallback(&dev));
    let pushes = || {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.get(2).map(String::as_str) == Some("push"))
            .count()
    };
    assert_eq!(pushes(), 2, "initial start plus one retry");
    assert_eq!(scrcpy::send(&dev, &msg), Ok(false));
    assert_eq!(pushes(), 2, "fallback must not retry or re-push");
}

#[test]
fn invalid_version_is_named_before_any_retry_or_fallback() {
    let _guard = TEST_LOCK.lock().unwrap();
    let (dev, calls) = counting_device("scrcpy-bad-version", "bad version");
    let msg = scrcpy::ControlMessage::Text("x".into());
    assert_eq!(
        scrcpy::send(&dev, &msg),
        Err("input_unavailable: scrcpy version".into())
    );
    assert!(!scrcpy::is_fallback(&dev));
    assert!(calls.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn early_server_exit_uses_stderr_for_version_and_otherwise_falls_back() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = TEST_LOCK.lock().unwrap();
    for (serial, stderr, want_version) in [
        (
            "scrcpy-early-version",
            "The server version (5.1) does not match the client (9.9)",
            true,
        ),
        ("scrcpy-early-other", "Injection permission denied", false),
    ] {
        let dir = std::env::temp_dir().join(format!("freefall-android-{}-{serial}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-adb");
        let body = format!(
            "#!/bin/sh\nshift 2\nverb=\"$1\"\nshift\n\
             if [ \"$verb\" = \"shell\" ]; then\n  devcmd=\"$1\"\n  case \"$devcmd\" in\n\
             cat\\ *) printf '%s\\n' '{stderr}' ;;\n\
             *app_process*) exit 1 ;;\n\
             *) exit 0 ;;\n  esac\n  exit 0\nfi\nexit 0\n"
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dev = Device {
            name: "test".into(),
            cfg: DeviceConfig {
                serial: serial.into(),
                policy: Policy::Playground,
                ..DeviceConfig::default()
            },
            adb: Adb::new(&script, serial),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared::default()),
            boot_id: "boot".into(),
        };
        let msg = scrcpy::ControlMessage::Text("x".into());
        if want_version {
            assert_eq!(
                scrcpy::send(&dev, &msg),
                Err("input_unavailable: scrcpy version".into()),
                "{serial}"
            );
            assert!(!scrcpy::is_fallback(&dev), "{serial}");
        } else {
            assert_eq!(scrcpy::send(&dev, &msg), Ok(false), "{serial}");
            assert!(scrcpy::is_fallback(&dev), "{serial}");
        }
        scrcpy::stop(&dev);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn stop_and_stop_all_clear_fallback_session_state() {
    let _guard = TEST_LOCK.lock().unwrap();
    let a = device("scrcpy-lifecycle-a");
    let b = device("scrcpy-lifecycle-b");
    scrcpy::force_adb_input(&a);
    scrcpy::force_adb_input(&b);
    assert!(scrcpy::is_fallback(&a));
    assert!(scrcpy::is_fallback(&b));

    scrcpy::stop(&a);
    assert!(!scrcpy::is_fallback(&a));
    assert!(scrcpy::is_fallback(&b));

    scrcpy::stop_all();
    assert!(!scrcpy::is_fallback(&b));
}
