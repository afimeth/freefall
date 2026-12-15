//! Shared helpers for the capture integration tests.
#![allow(dead_code)]

use std::sync::Arc;

use freefall_android::adb::Adb;
use freefall_android::device::{Device, DeviceConfig};
use freefall_android::testing::FakeAdb;
use freefall_client_core::privacy::TargetBinding;

pub const SERIAL: &str = "capture-test-serial";
pub const BOOT: &str = "boot-id-1";
pub const FOCUS: &str = "com.android.launcher3/.Launcher";

pub fn binding() -> TargetBinding {
    TargetBinding { pid: 0x4E34_0001, start_time: 0x1234_5678_9abc }
}

pub fn png_rgb(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    assert_eq!(rgb.len(), (w * h * 3) as usize);
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgb).unwrap();
    }
    out
}

pub fn png_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
    }
    out
}

pub fn solid_png(w: u32, h: u32, c: [u8; 3]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..w * h {
        rgb.extend_from_slice(&c);
    }
    png_rgb(w, h, &rgb)
}

/// A device whose canned adb replies describe an awake, online tablet.
pub fn setup(cfg: DeviceConfig, png: &[u8]) -> (Arc<FakeAdb>, Arc<Device>) {
    let fake = Arc::new(FakeAdb::new());
    fake.on("screencap", png.to_vec());
    fake.on("boot_id", format!("{BOOT}\n"));
    fake.on("wm size", "Physical size: 1080x1920\n");
    fake.on("dumpsys input", "SurfaceOrientation: 0\n");
    fake.on("dumpsys power", "mWakefulness=Awake\n");
    fake.on("dumpsys window", format!("  mCurrentFocus=Window{{abc u0 {FOCUS}}}\n"));
    let adb = Adb::with_runner(SERIAL, fake.clone());
    let dev = Arc::new(Device::new("tab", cfg, adb, binding(), BOOT.to_string()));
    (fake, dev)
}

/// Width and height from a JPEG's SOF marker.
pub fn jpeg_size(jpeg: &[u8]) -> Option<(u32, u32)> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        let marker = jpeg[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
            let s = jpeg.get(i + 5..i + 9)?;
            let h = u16::from_be_bytes([s[0], s[1]]) as u32;
            let w = u16::from_be_bytes([s[2], s[3]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}
