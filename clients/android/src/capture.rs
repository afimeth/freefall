//! `AndroidCapture`: capture over `adb exec-out "screencap | gzip -1"` (raw
//! framebuffer compressed on the device; design section 4).
//!
//! Each grab decodes the PNG, box-downscales to `max_edge`, encodes JPEG at
//! `jpeg_quality`, and records `size`, the 1/8 grayscale thumbnail,
//! `frame_map` and `focus` in `Shared`. The whole device is one stand-in
//! window owned by the binding, so a frame always carries `owner =
//! Some(binding)`.
//!
//! Errors follow the section 4.2 table: short adb drops are `capture_stale`
//! and the session reconnects; a drop of `gone_after_s` or longer, or a
//! changed boot id, is `capture_ended` and the supervisor rebuilds the
//! device.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;

use crate::adb::AdbState;
use crate::device::{Device, FrameMap, Thumb};
use crate::image;

pub const SCREENCAP_TIMEOUT: Duration = Duration::from_secs(6);
/// Raw screencap piped through gzip on the device: the framebuffer is
/// compressed before the tailnet transfer, unlike PNG which is already
/// deflated (3.7 MB over ~4.8 s versus ~2 s gzipped raw on the tab).
pub const SCREENCAP_COMMAND: &str = "screencap | gzip -1";
pub const DISPLAY_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
pub const DISPLAY_ID: u32 = 1;
/// Recent grabbed frames kept per device until the next command batch ends,
/// so a tap cannot pass against a frame captured after the one the model
/// planned on.
const RECENT_FRAME_LIMIT: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentFrame {
    pub thumb: Thumb,
    pub focus: Option<String>,
}

fn recent_map() -> &'static Mutex<HashMap<String, VecDeque<RecentFrame>>> {
    static RECENT: OnceLock<Mutex<HashMap<String, VecDeque<RecentFrame>>>> = OnceLock::new();
    RECENT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record one captured frame in the per-device recent-frame ring.
pub fn record_recent(dev: &Device, thumb: Thumb, focus: Option<String>) {
    let serial = dev.adb.serial().to_string();
    let mut map = recent_map().lock().unwrap_or_else(|e| e.into_inner());
    let ring = map.entry(serial).or_default();
    ring.push_back(RecentFrame { thumb, focus });
    while ring.len() > RECENT_FRAME_LIMIT {
        ring.pop_front();
    }
}

/// Frames grabbed for this device since the last command batch ended.
pub fn recent_frames(dev: &Device) -> Vec<RecentFrame> {
    let serial = dev.adb.serial().to_string();
    let map = recent_map().lock().unwrap_or_else(|e| e.into_inner());
    map.get(&serial).map(|ring| ring.iter().cloned().collect()).unwrap_or_default()
}

/// Reset the recent-frame history to one fresh frame after a refusal, or
/// empty it when no fresh thumbnail was obtained.
pub fn reset_recent(dev: &Device, thumb: Option<Thumb>, focus: Option<String>) {
    let serial = dev.adb.serial().to_string();
    let mut map = recent_map().lock().unwrap_or_else(|e| e.into_inner());
    match thumb {
        Some(thumb) => {
            let mut ring = VecDeque::new();
            ring.push_back(RecentFrame { thumb, focus });
            map.insert(serial, ring);
        }
        None => {
            map.remove(&serial);
        }
    }
}

/// End a command batch: later checks only require agreement with frames
/// grabbed after this point.
pub fn clear_recent(dev: &Device) {
    let serial = dev.adb.serial().to_string();
    recent_map().lock().unwrap_or_else(|e| e.into_inner()).remove(&serial);
}

pub struct AndroidCapture {
    dev: Arc<Device>,
    boot_id: String,
    max_edge: u32,
    quality: u8,
    gone_after: Duration,
}

impl AndroidCapture {
    pub fn new(dev: Arc<Device>) -> AndroidCapture {
        let boot_id = dev.boot_id.clone();
        let max_edge = dev.cfg.max_edge;
        let quality = dev.cfg.jpeg_quality;
        let gone_after = Duration::from_secs(dev.cfg.gone_after_s);
        AndroidCapture { dev, boot_id, max_edge, quality, gone_after }
    }

    fn check_boot(&mut self) -> Result<(), String> {
        match self.dev.adb.boot_id() {
            Ok(id) if id != self.boot_id => Err("capture_ended: device rebooted".to_string()),
            Ok(_) => Ok(()),
            Err(e) => Err(adb_error(&self.dev, &e, self.gone_after)),
        }
    }

    /// Current device pixels: the last screencap's size, or before the first
    /// one `wm size` rotated by `dumpsys input` SurfaceOrientation.
    fn size(&self) -> (u32, u32) {
        let known = {
            let shared = self.dev.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.size
        };
        if known.0 > 0 && known.1 > 0 {
            return known;
        }
        self.query_size().unwrap_or((0, 0))
    }

    fn query_size(&self) -> Result<(u32, u32), String> {
        let wm = self.dev.adb.shell("wm size", DISPLAY_QUERY_TIMEOUT)?;
        let (w, h) = parse_wm_size(&wm).ok_or_else(|| "capture: no wm size".to_string())?;
        let orientation = self
            .dev
            .adb
            .shell("dumpsys input", DISPLAY_QUERY_TIMEOUT)
            .ok()
            .and_then(|t| parse_surface_orientation(&t))
            .unwrap_or(0);
        Ok(if orientation % 2 == 1 { (h, w) } else { (w, h) })
    }

    fn screen_on(&self) -> bool {
        let cmd = "dumpsys power | grep -E 'mWakefulness=|Display Power: state='";
        match self.dev.adb.shell(cmd, DISPLAY_QUERY_TIMEOUT) {
            Ok(out) => parse_screen_on(&out),
            Err(_) => true,
        }
    }
}

impl Capture for AndroidCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let (w, h) = self.size();
        vec![DisplayInfo {
            id: DISPLAY_ID,
            width_pt: w as f64,
            height_pt: h as f64,
            scale: 1.0,
            origin: [0.0, 0.0],
        }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        if display != DISPLAY_ID {
            return None;
        }
        let (w, h) = self.size();
        (w > 0 && h > 0).then_some([0.0, 0.0, w as f64, h as f64])
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let (w, h) = self.size();
        vec![WindowInfo {
            owner: self.dev.binding,
            rect: [0.0, 0.0, w as f64, h as f64],
            on_screen: self.screen_on(),
        }]
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        if display != DISPLAY_ID {
            return Err(format!("capture_stale: no display {display}"));
        }
        self.check_boot()?;
        let bytes = screencap(&self.dev, self.gone_after)?;
        let img = decode_screencap(&bytes)?;
        let (dw, dh) = (img.width, img.height);
        if !region_matches(plan.region, [0.0, 0.0, dw as f64, dh as f64]) {
            // Record the new geometry right away so the next displays() and
            // display_bounds() call returns the rotated size and the retry
            // after this stale error uses bounds that match the screencap.
            let mut shared = self.dev.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.size = (dw, dh);
            return Err("capture_stale: display size changed".to_string());
        }
        let thumb = image::thumb(&img);
        let scaled = image::downscale(&img, self.max_edge);
        let jpeg = image::to_jpeg(&scaled, self.quality)?;
        let focus = self.dev.adb.focus().ok().flatten();
        {
            let mut shared = self.dev.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.size = (dw, dh);
            shared.last_thumb = Some(thumb.clone());
            shared.frame_map = Some(FrameMap { dev: (dw, dh), frame: (scaled.width, scaled.height) });
            shared.focus = focus.clone();
            shared.offline_since = None;
        }
        record_recent(&self.dev, thumb, focus);
        Ok(Frame { jpeg, width: scaled.width, height: scaled.height, owner: Some(self.dev.binding) })
    }
}

/// A fresh screencap decoded to its 1/8 grayscale thumbnail, for the safety
/// rule that compares the screen under a tap with `Shared.last_thumb`
/// (design rule 7). It does not overwrite `Shared`; the caller updates it
/// when a refusal needs it.
pub fn fresh_thumb(dev: &Device) -> Result<Thumb, String> {
    let gone_after = Duration::from_secs(dev.cfg.gone_after_s);
    let bytes = screencap(dev, gone_after)?;
    let img = decode_screencap(&bytes)?;
    Ok(image::thumb(&img))
}

/// Decode gzip-compressed raw screencap output, accepting a plain PNG or raw
/// screencap too (tests and older server output).
fn decode_screencap(bytes: &[u8]) -> Result<image::Image, String> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut raw)
            .map_err(|e| format!("capture_stale: bad screencap (gzip: {e})"))?;
        return decode_payload(&raw);
    }
    decode_payload(bytes)
}

fn decode_payload(bytes: &[u8]) -> Result<image::Image, String> {
    let decoded = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        image::decode_png(bytes)
    } else {
        image::decode_raw_screencap(bytes)
    };
    decoded.map_err(|e| format!("capture_stale: bad screencap ({e})"))
}

/// Run `screencap | gzip -1` and apply the offline/gone tracking to `Shared`.
fn screencap(dev: &Device, gone_after: Duration) -> Result<Vec<u8>, String> {
    match dev.adb.exec_out(SCREENCAP_COMMAND, SCREENCAP_TIMEOUT) {
        Ok(bytes) => {
            dev.shared.lock().unwrap_or_else(|e| e.into_inner()).offline_since = None;
            if bytes.is_empty() {
                Err("capture_stale: bad screencap (empty output)".to_string())
            } else {
                Ok(bytes)
            }
        }
        Err(e) => Err(adb_error(dev, &e, gone_after)),
    }
}

fn adb_error(dev: &Device, e: &str, gone_after: Duration) -> String {
    match dev.adb.state() {
        AdbState::Offline | AdbState::Unauthorized | AdbState::Missing => {
            let now = Instant::now();
            let since = {
                let mut shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
                *shared.offline_since.get_or_insert(now)
            };
            if now.saturating_duration_since(since) >= gone_after {
                format!("capture_ended: adb device gone ({})", dev.adb.serial())
            } else {
                format!("capture_stale: adb offline ({})", dev.adb.serial())
            }
        }
        AdbState::Device => format!("capture_stale: bad screencap ({e})"),
    }
}

fn region_matches(a: [f64; 4], b: [f64; 4]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() <= 0.5)
}

/// `Override size:` wins over `Physical size:` when both are present.
pub fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut over = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Override size:") {
            over = parse_wh(rest);
        } else if let Some(rest) = line.strip_prefix("Physical size:") {
            physical = parse_wh(rest);
        }
    }
    over.or(physical)
}

fn parse_wh(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once('x')?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// `SurfaceOrientation: 0..3` from `dumpsys input`.
pub fn parse_surface_orientation(text: &str) -> Option<u32> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("SurfaceOrientation:") {
            if let Ok(v) = rest.trim().parse::<u32>() {
                return Some(v % 4);
            }
        }
    }
    None
}

/// False while the display is off (`mWakefulness=Asleep` or `Dozing`).
pub fn parse_screen_on(text: &str) -> bool {
    let asleep = text.lines().any(|line| {
        let line = line.trim();
        line.contains("mWakefulness=Asleep")
            || line.contains("mWakefulness=Dozing")
            || line.starts_with("mScreenOn=false")
            || line.starts_with("Display Power: state=OFF")
    });
    !asleep
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeviceConfig;
    use crate::device::Device;
    use crate::testing::FakeAdb;
    use freefall_client_core::privacy::TargetBinding;

    #[test]
    fn windows_filters_dumpsys_power_on_the_device() {
        let fake = Arc::new(FakeAdb::new());
        fake.on("dumpsys power", "mWakefulness=Awake\nDisplay Power: state=ON\n");
        let dev = Arc::new(Device {
            name: "test".into(),
            cfg: DeviceConfig { serial: "capture-filter".into(), ..DeviceConfig::default() },
            adb: fake.adb("capture-filter"),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: std::sync::Mutex::new(crate::device::Shared {
                size: (640, 800),
                ..crate::device::Shared::default()
            }),
            boot_id: "boot".into(),
        });
        let cap = AndroidCapture::new(dev);
        assert!(cap.windows()[0].on_screen);
        let calls = fake.calls();
        let shell = calls
            .iter()
            .find_map(|a| (a.get(2).map(String::as_str) == Some("shell")).then(|| a.get(3).cloned()).flatten())
            .expect("shell call");
        assert_eq!(
            shell,
            "dumpsys power | grep -E 'mWakefulness=|Display Power: state='"
        );
    }
}
