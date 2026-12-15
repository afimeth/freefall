mod capture_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use capture_support::{BOOT, SERIAL, binding, setup, solid_png};
use freefall_android::adb::{Adb, AdbState};
use freefall_android::capture::{AndroidCapture, fresh_thumb};
use freefall_android::device::{Device, DeviceConfig};
use freefall_android::testing::FakeAdb;
use freefall_client_core::backend::Capture;
use freefall_client_core::privacy::CapturePlan;

fn cfg(gone_after_s: u64) -> DeviceConfig {
    DeviceConfig { max_edge: 1568, jpeg_quality: 80, gone_after_s, ..DeviceConfig::default() }
}

fn plan() -> CapturePlan {
    CapturePlan { region: [0.0, 0.0, 1080.0, 1920.0], keep: None, windows: None }
}

#[test]
fn adb_offline_shorter_than_gone_after_is_capture_stale() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.set_state(AdbState::Offline);
    let mut cap = AndroidCapture::new(dev.clone());

    let err = cap.grab(1, &plan()).unwrap_err();
    assert_eq!(err, format!("capture_stale: adb offline ({SERIAL})"));
    assert!(dev.shared.lock().unwrap().offline_since.is_some());

    // A second failure inside the window stays stale, not ended.
    let err = cap.grab(1, &plan()).unwrap_err();
    assert_eq!(err, format!("capture_stale: adb offline ({SERIAL})"));
}

#[test]
fn adb_offline_for_gone_after_is_capture_ended() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.set_state(AdbState::Offline);
    dev.shared.lock().unwrap().offline_since = Some(Instant::now() - Duration::from_secs(120));
    let mut cap = AndroidCapture::new(dev);

    let err = cap.grab(1, &plan()).unwrap_err();
    assert_eq!(err, format!("capture_ended: adb device gone ({SERIAL})"));
}

#[test]
fn missing_device_uses_the_same_offline_table() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.set_state(AdbState::Missing);
    let mut cap = AndroidCapture::new(dev.clone());
    assert_eq!(cap.grab(1, &plan()).unwrap_err(), format!("capture_stale: adb offline ({SERIAL})"));

    dev.shared.lock().unwrap().offline_since = Some(Instant::now() - Duration::from_secs(61));
    assert_eq!(cap.grab(1, &plan()).unwrap_err(), format!("capture_ended: adb device gone ({SERIAL})"));
}

#[test]
fn boot_id_change_is_capture_ended_rebooted() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.on("boot_id", "boot-id-2\n");
    let mut cap = AndroidCapture::new(dev);
    assert_eq!(cap.grab(1, &plan()).unwrap_err(), "capture_ended: device rebooted");
}

#[test]
fn decode_failure_and_empty_output_are_capture_stale_bad_screencap() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    let mut cap = AndroidCapture::new(dev);

    fake.on("screencap", b"not a png at all".to_vec());
    let err = cap.grab(1, &plan()).unwrap_err();
    assert!(err.starts_with("capture_stale: bad screencap ("), "got {err}");

    fake.on("screencap", Vec::new());
    let err = cap.grab(1, &plan()).unwrap_err();
    assert!(err.starts_with("capture_stale: bad screencap ("), "got {err}");
}

#[test]
fn other_screencap_error_while_online_is_bad_screencap() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.fail("screencap", "adb: device busy");
    let mut cap = AndroidCapture::new(dev);
    assert_eq!(cap.grab(1, &plan()).unwrap_err(), "capture_stale: bad screencap (adb: device busy)");
}

#[test]
fn successful_screencap_clears_the_offline_timer() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (_fake, dev) = setup(cfg(60), &png);
    dev.shared.lock().unwrap().offline_since = Some(Instant::now() - Duration::from_secs(120));
    let mut cap = AndroidCapture::new(dev.clone());
    cap.grab(1, &plan()).expect("grab");
    assert!(dev.shared.lock().unwrap().offline_since.is_none());
}

#[test]
fn fresh_thumb_returns_a_thumbnail_and_does_not_overwrite_shared() {
    let png = solid_png(1080, 1920, [255, 255, 255]);
    let (_fake, dev) = setup(cfg(60), &png);
    let t = fresh_thumb(&dev).expect("fresh thumb");
    assert_eq!((t.w, t.h), (135, 240));
    assert!(t.px.iter().all(|&v| v == 255));
    assert!(dev.shared.lock().unwrap().last_thumb.is_none());
}

#[test]
fn fresh_thumb_reports_offline_and_gone() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(60), &png);
    fake.set_state(AdbState::Offline);
    assert_eq!(fresh_thumb(&dev).unwrap_err(), format!("capture_stale: adb offline ({SERIAL})"));

    dev.shared.lock().unwrap().offline_since = Some(Instant::now() - Duration::from_secs(120));
    assert_eq!(fresh_thumb(&dev).unwrap_err(), format!("capture_ended: adb device gone ({SERIAL})"));

    fake.set_state(AdbState::Device);
    fake.on("screencap", b"junk".to_vec());
    assert!(fresh_thumb(&dev).unwrap_err().starts_with("capture_stale: bad screencap ("));
}

#[test]
fn boot_probe_answers_for_the_stand_in_binding_only() {
    use freefall_android::device::BootProbe;
    use freefall_client_core::privacy::ProcessProbe;

    let png = solid_png(8, 8, [0, 0, 0]);
    let (_fake, dev) = setup(cfg(60), &png);
    let probe = BootProbe(dev.clone());
    let b = binding();
    assert_eq!(probe.start_time(b.pid), Some(b.start_time));
    assert_eq!(probe.start_time(b.pid + 1), None);
}

#[test]
fn thread_local_current_device_round_trips() {
    use freefall_android::device::{BootProbe, current, set_current};
    use freefall_client_core::privacy::ProcessProbe;

    assert!(current().is_none());
    let fake = Arc::new(FakeAdb::new());
    let adb = Adb::with_runner(SERIAL, fake);
    let dev = Arc::new(Device::new("tab", cfg(60), adb, binding(), BOOT.to_string()));
    set_current(dev.clone());
    let got = current().expect("current set");
    assert_eq!(got.name, "tab");
    assert_eq!(BootProbe(got).start_time(binding().pid), Some(binding().start_time));
}
