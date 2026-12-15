//! Read-only live capture probe (design section 4 / package A live check).
//!
//! Usage: `capture_probe SERIAL [ITERATIONS]` (or run with `cargo run
//! --example capture_probe -p freefall-android -- SERIAL`).
//!
//! It only runs `screencap -p` and read-only `adb shell` queries; it never
//! taps, types or opens anything. Prints millisecond timings for the display
//! queries, each grab (decode, downscale, JPEG, focus) and a fresh thumbnail.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use freefall_android::adb::Adb;
use freefall_android::capture::{AndroidCapture, fresh_thumb};
use freefall_android::device::{Device, DeviceConfig};
use freefall_client_core::backend::Capture;
use freefall_client_core::privacy::{CapturePlan, TargetBinding};

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(serial) = args.get(1).cloned() else {
        eprintln!("usage: capture_probe SERIAL [ITERATIONS]");
        std::process::exit(2);
    };
    let iterations: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    let bin = std::env::var("ADB_BIN").unwrap_or_else(|_| "adb".to_string());
    let adb = Adb::new(Path::new(&bin), &serial);

    let t = Instant::now();
    let boot = match adb.boot_id() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("device {serial}: boot id: {e}");
            std::process::exit(1);
        }
    };
    println!("device {serial}: state={:?} boot_id={boot} ({:.0} ms)", adb.state(), ms(t));

    let cfg = DeviceConfig { max_edge: 1568, jpeg_quality: 80, gone_after_s: 60, ..DeviceConfig::default() };
    let binding = TargetBinding { pid: 0x4E34_0001, start_time: 0 };
    let dev = Arc::new(Device::new(serial.clone(), cfg, adb, binding, boot));
    let mut cap = AndroidCapture::new(dev.clone());

    let t = Instant::now();
    let displays = cap.displays();
    let bounds = cap.display_bounds(1);
    println!("displays: {displays:?} bounds={bounds:?} ({:.0} ms)", ms(t));

    let t = Instant::now();
    let windows = cap.windows();
    println!("windows: {windows:?} ({:.0} ms)", ms(t));

    let region = bounds.unwrap_or_else(|| {
        let d = &displays[0];
        [d.origin[0], d.origin[1], d.width_pt, d.height_pt]
    });
    let plan = CapturePlan { region, keep: None, windows: None };

    for i in 0..iterations {
        let t = Instant::now();
        match cap.grab(1, &plan) {
            Ok(frame) => {
                let elapsed = ms(t);
                let shared = dev.shared.lock().unwrap();
                let thumb = shared.last_thumb.as_ref().map(|t| (t.w, t.h)).unwrap_or((0, 0));
                println!(
                    "grab {}: {}x{} jpeg={} bytes owner={:?} dev_size={:?} thumb={}x{} focus={:?} ({elapsed:.0} ms)",
                    i + 1,
                    frame.width,
                    frame.height,
                    frame.jpeg.len(),
                    frame.owner,
                    shared.size,
                    thumb.0,
                    thumb.1,
                    shared.focus,
                );
            }
            Err(e) => println!("grab {}: error {e} ({:.0} ms)", i + 1, ms(t)),
        }
    }

    let t = Instant::now();
    match fresh_thumb(&dev) {
        Ok(thumb) => println!("fresh_thumb: {}x{} ({:.0} ms)", thumb.w, thumb.h, ms(t)),
        Err(e) => println!("fresh_thumb: error {e} ({:.0} ms)", ms(t)),
    }
}
