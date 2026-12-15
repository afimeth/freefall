use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{Device, Shared};
use freefall_android::scrcpy;
use freefall_client_core::privacy::TargetBinding;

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

#[test]
fn stop_and_stop_all_clear_fallback_session_state() {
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
