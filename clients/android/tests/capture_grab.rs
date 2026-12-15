mod capture_support;

use capture_support::{FOCUS, SERIAL, binding, jpeg_size, setup, solid_png};
use freefall_android::capture::{AndroidCapture, parse_screen_on, parse_surface_orientation, parse_wm_size};
use freefall_android::device::DeviceConfig;
use freefall_client_core::backend::Capture;
use freefall_client_core::privacy::CapturePlan;

fn cfg() -> DeviceConfig {
    DeviceConfig { max_edge: 1568, jpeg_quality: 80, gone_after_s: 60, ..DeviceConfig::default() }
}

fn full_plan(w: f64, h: f64) -> CapturePlan {
    CapturePlan { region: [0.0, 0.0, w, h], keep: None, windows: None }
}

#[test]
fn grab_decodes_downscales_and_updates_shared() {
    let png = solid_png(1080, 1920, [10, 20, 30]);
    let (fake, dev) = setup(cfg(), &png);
    let mut cap = AndroidCapture::new(dev.clone());

    let frame = cap.grab(1, &full_plan(1080.0, 1920.0)).expect("grab");
    // 1080x1920 with max_edge 1568 -> 882x1568.
    assert_eq!((frame.width, frame.height), (882, 1568));
    assert_eq!(jpeg_size(&frame.jpeg), Some((882, 1568)));
    assert_eq!(frame.owner, Some(binding()));

    let shared = dev.shared.lock().unwrap();
    assert_eq!(shared.size, (1080, 1920));
    let thumb = shared.last_thumb.as_ref().expect("thumb stored");
    assert_eq!((thumb.w, thumb.h), (135, 240));
    assert_eq!(shared.frame_map.map(|m| (m.dev, m.frame)), Some(((1080, 1920), (882, 1568))));
    assert_eq!(shared.focus.as_deref(), Some(FOCUS));
    assert!(shared.offline_since.is_none());
    drop(shared);

    let calls = fake.calls();
    let screencap = calls.iter().find(|c| c.join(" ").contains("screencap")).expect("screencap call");
    let expected: Vec<String> = ["-s", SERIAL, "exec-out", "screencap | gzip -1"].iter().map(|s| s.to_string()).collect();
    assert_eq!(screencap, &expected);
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}

fn raw_screencap_rgba(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [w, h, 1, 1] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for _ in 0..w * h {
        out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    out
}

#[test]
fn grab_decompresses_raw_screencap_piped_through_gzip() {
    let raw = raw_screencap_rgba(64, 128, [12, 34, 56]);
    let (fake, dev) = setup(cfg(), &gzip(&raw));
    let mut cap = AndroidCapture::new(dev.clone());
    let frame = cap.grab(1, &full_plan(64.0, 128.0)).expect("grab");
    assert_eq!((frame.width, frame.height), (64, 128));
    assert_eq!(jpeg_size(&frame.jpeg), Some((64, 128)));
    assert_eq!(dev.shared.lock().unwrap().size, (64, 128));
    assert!(fake.calls().iter().any(|c| c.join(" ").contains("screencap | gzip -1")));
}

#[test]
fn grab_rejects_plan_for_another_display_size() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (_fake, dev) = setup(cfg(), &png);
    let mut cap = AndroidCapture::new(dev);
    let err = cap.grab(1, &full_plan(1080.0, 1000.0)).unwrap_err();
    assert_eq!(err, "capture_stale: display size changed");
    assert_eq!(cap.grab(2, &full_plan(1080.0, 1920.0)).unwrap_err(), "capture_stale: no display 2");
}

#[test]
fn rotation_mid_session_updates_bounds_so_the_next_grab_matches() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(), &png);
    let mut cap = AndroidCapture::new(dev.clone());

    cap.grab(1, &full_plan(1080.0, 1920.0)).expect("portrait grab");
    assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1080.0, 1920.0]));

    // The device rotates; the core still sends the old bounds for one grab.
    fake.on("screencap", solid_png(1920, 1080, [0, 0, 0]));
    let err = cap.grab(1, &full_plan(1080.0, 1920.0)).unwrap_err();
    assert_eq!(err, "capture_stale: display size changed");

    // The rejected screencap still records the rotated geometry, so the next
    // display_bounds/displays and the retry grab agree with the new frame.
    assert_eq!(dev.shared.lock().unwrap().size, (1920, 1080));
    assert_eq!(cap.displays()[0].width_pt, 1920.0);
    assert_eq!(cap.displays()[0].height_pt, 1080.0);
    assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1920.0, 1080.0]));
    assert_eq!(cap.windows()[0].rect, [0.0, 0.0, 1920.0, 1080.0]);

    let frame = cap.grab(1, &full_plan(1920.0, 1080.0)).expect("landscape grab");
    assert_eq!((frame.width, frame.height), (1568, 882));
    assert_eq!(frame.owner, Some(binding()));
}

#[test]
fn displays_and_bounds_follow_rotation() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(), &png);
    let mut cap = AndroidCapture::new(dev.clone());

    // Before the first screencap, wm size + SurfaceOrientation define the display.
    assert_eq!(cap.displays()[0].width_pt, 1080.0);
    assert_eq!(cap.displays()[0].height_pt, 1920.0);
    assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1080.0, 1920.0]));
    assert_eq!(cap.display_bounds(2), None);
    assert_eq!(cap.displays()[0].scale, 1.0);
    assert_eq!(cap.displays()[0].id, 1);
    assert_eq!(cap.displays()[0].origin, [0.0, 0.0]);

    // Rotate to landscape before the first grab: wm size stays, orientation is 1.
    fake.on("dumpsys input", "  SurfaceOrientation: 1\n");
    assert_eq!(cap.displays()[0].width_pt, 1920.0);
    assert_eq!(cap.displays()[0].height_pt, 1080.0);
    assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1920.0, 1080.0]));

    // A rotated 1920x1080 screencap becomes the new source of truth.
    fake.on("screencap", solid_png(1920, 1080, [0, 0, 0]));
    let frame = cap.grab(1, &full_plan(1920.0, 1080.0)).expect("rotated grab");
    assert_eq!(frame.width, 1568);
    assert_eq!(frame.height, 882);
    assert_eq!(cap.displays()[0].width_pt, 1920.0);
    assert_eq!(cap.displays()[0].height_pt, 1080.0);
    assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1920.0, 1080.0]));

    // The last screencap wins even if the orientation command is stale.
    fake.on("dumpsys input", "  SurfaceOrientation: 0\n");
    assert_eq!(cap.displays()[0].width_pt, 1920.0);
    assert_eq!(cap.displays()[0].height_pt, 1080.0);
}

#[test]
fn windows_reports_on_screen_false_while_display_is_off() {
    let png = solid_png(1080, 1920, [0, 0, 0]);
    let (fake, dev) = setup(cfg(), &png);
    let cap = AndroidCapture::new(dev);

    let awake = cap.windows();
    assert_eq!(awake.len(), 1);
    assert_eq!(awake[0].owner, binding());
    assert_eq!(awake[0].rect, [0.0, 0.0, 1080.0, 1920.0]);
    assert!(awake[0].on_screen);

    fake.on("dumpsys power", "mWakefulness=Asleep\n");
    assert!(!cap.windows()[0].on_screen);

    fake.on("dumpsys power", "mWakefulness=Dozing\n");
    assert!(!cap.windows()[0].on_screen);

    fake.on("dumpsys power", "mWakefulness=Awake\n");
    assert!(cap.windows()[0].on_screen);
}

#[test]
fn parsers_handle_fixture_shapes() {
    assert_eq!(parse_wm_size("Physical size: 2560x1600\n"), Some((2560, 1600)));
    assert_eq!(
        parse_wm_size("Physical size: 1080x1920\nOverride size: 720x1280\n"),
        Some((720, 1280))
    );
    assert_eq!(parse_wm_size("garbage"), None);
    assert_eq!(parse_surface_orientation("  SurfaceOrientation: 3\n"), Some(3));
    assert_eq!(parse_surface_orientation("nothing"), None);
    assert!(parse_screen_on("mWakefulness=Awake\n"));
    assert!(!parse_screen_on("mWakefulness=Asleep\n"));
    assert!(!parse_screen_on("mScreenOn=false\n"));
    assert!(!parse_screen_on("Display Power: state=OFF\n"));
    assert!(parse_screen_on("Display Power: state=ON\n"));
}
