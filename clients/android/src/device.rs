//! The per-device state the Android backends share.
//!
//! A phone has no window to bind to, so the session binds to a **stand-in**
//! `TargetBinding` for the whole screen: the pid half is derived from the adb
//! serial, the start-time half from the device's boot id. A reboot changes the
//! boot id, which makes the capture path end the session and lets the
//! supervisor build a fresh binding.
//!
//! The core `Launcher` is a plain `fn(&str)` and cannot carry a device. Each
//! device thread stores its device in a thread-local before `run_fleet`, so
//! `launch::open_app(name)` sees the right device without a core change.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard};

use freefall_client_core::privacy::{ProcessProbe, TargetBinding};

use crate::adb::Adb;
pub use crate::config::DeviceConfig;

/// One Android device as a fleet machine.
pub struct Device {
    pub name: String,
    pub cfg: DeviceConfig,
    pub adb: Adb,
    pub binding: TargetBinding,
    pub shared: Mutex<Shared>,
    /// The boot id the binding was derived from.
    pub boot_id: String,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("name", &self.name)
            .field("serial", &self.cfg.serial)
            .field("binding", &self.binding)
            .field("boot_id", &self.boot_id)
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Build a device and seed the shared state with its boot id.
    pub fn new(
        name: impl Into<String>,
        cfg: DeviceConfig,
        adb: Adb,
        binding: TargetBinding,
        boot_id: String,
    ) -> Device {
        Device {
            name: name.into(),
            cfg,
            adb,
            binding,
            shared: Mutex::new(Shared {
                boot_id_now: Some(boot_id.clone()),
                ..Shared::default()
            }),
            boot_id,
        }
    }

    /// The shared state, without panicking on a poisoned lock.
    pub fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the capture, UI-tree and safety paths share on one device.
#[derive(Debug, Default)]
pub struct Shared {
    /// Device pixels of the current rotation.
    pub size: (u32, u32),
    /// The last sent frame's screen, grayscale at 1/8 scale.
    pub last_thumb: Option<Thumb>,
    /// Frame pixels to device pixels for the last frame.
    pub frame_map: Option<FrameMap>,
    /// The front package/activity read right after the last screencap.
    pub focus: Option<String>,
    /// The last UI tree, valid only for its fingerprint.
    pub tree: Option<CachedTree>,
    /// Fingerprint of an in-flight on-demand UI-tree refresh.
    pub refreshing: Option<u64>,
    /// Duration of the most recent uiautomator dump, for scaling tree waits.
    pub last_dump: Option<std::time::Duration>,
    /// When adb was first seen offline; `gone_after_s` counts from here.
    pub offline_since: Option<std::time::Instant>,
    /// The boot id read most recently; `BootProbe` matches it against the
    /// binding's boot id so a reboot is visible through the process probe.
    pub boot_id_now: Option<String>,
}

/// A grayscale thumbnail at 1/8 scale (for fresh-capture and tree fingerprints).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumb {
    pub w: u32,
    pub h: u32,
    /// One byte per pixel, row-major, `w * h` bytes.
    pub px: Vec<u8>,
}

impl Thumb {
    pub fn pixel(&self, x: u32, y: u32) -> Option<u8> {
        if x >= self.w || y >= self.h {
            return None;
        }
        self.px.get((y as usize) * (self.w as usize) + x as usize).copied()
    }
}

/// The mapping of the last frame's pixels to the device's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMap {
    pub dev: (u32, u32),
    pub frame: (u32, u32),
}

/// One uiautomator node, with device-pixel bounds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiNode {
    pub class: String,
    pub package: String,
    pub text: String,
    pub desc: String,
    pub res_id: String,
    pub hint: String,
    /// `x1, y1, x2, y2` in device pixels.
    pub bounds: [i32; 4],
    pub clickable: bool,
    pub enabled: bool,
    pub editable: bool,
    pub password: bool,
    pub checkable: bool,
    pub children: Vec<UiNode>,
}

/// A UI tree and the screen state it was dumped from.
#[derive(Debug, Clone)]
pub struct CachedTree {
    pub fingerprint: u64,
    pub focus: String,
    pub at: std::time::Instant,
    pub roots: Vec<UiNode>,
}

/// The deepest node whose bounds contain the point.
pub fn node_at(roots: &[UiNode], x: i32, y: i32) -> Option<&UiNode> {
    fn contains(n: &UiNode, x: i32, y: i32) -> bool {
        let [x1, y1, x2, y2] = n.bounds;
        x >= x1 && x <= x2 && y >= y1 && y <= y2
    }
    fn walk(n: &UiNode, x: i32, y: i32) -> Option<&UiNode> {
        // A malformed dump can put a child outside its parent; search children
        // first so the deepest containing node still wins.
        for c in &n.children {
            if let Some(found) = walk(c, x, y) {
                return Some(found);
            }
        }
        contains(n, x, y).then_some(n)
    }
    roots.iter().find_map(|r| walk(r, x, y))
}

const FNV_OFFSET_32: u32 = 0x811c_9dc5;
const FNV_PRIME_32: u32 = 0x0100_0193;
const FNV_OFFSET_64: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME_64: u64 = 0x0000_0100_0000_01b3;

/// 32-bit FNV-1a, used for the stand-in pid.
pub fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h = FNV_OFFSET_32;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(FNV_PRIME_32);
    }
    h
}

/// 64-bit FNV-1a, used for the stand-in start time and screen fingerprints.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET_64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME_64);
    }
    h
}

/// The stand-in binding for a device: whole screen, stable across sessions
/// until the device reboots.
pub fn stand_in_binding(serial: &str, boot_id: &str) -> TargetBinding {
    TargetBinding {
        pid: 0x4E34_0000 | (fnv1a(serial.as_bytes()) & 0xFFFF),
        start_time: fnv1a64(boot_id.as_bytes()),
    }
}

/// A 64-bit hash of (focus, thumbnail quantised to 16 levels), for cache
/// validity. The same screen at the same focus gives the same value. The
/// top 5% of the screen (the status bar, where a live clock or network-rate
/// indicator ticks) is excluded so it does not invalidate every tree dump.
/// On a 1600-px-tall screen that is 80 px, covering the oppo status bar
/// (text reaches about y=44) and the tab's 48 px status bar.
pub fn fingerprint(focus: &str, thumb: &Thumb) -> u64 {
    let mut h = FNV_OFFSET_64;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME_64);
        }
    };
    feed(focus.as_bytes());
    feed(&thumb.w.to_le_bytes());
    feed(&thumb.h.to_le_bytes());
    let skip_rows = ((thumb.h as usize) * 5).div_ceil(100).min((thumb.h as usize).saturating_sub(1));
    let w = thumb.w as usize;
    for y in skip_rows..thumb.h as usize {
        let start = y * w;
        let end = start + w;
        if let Some(row) = thumb.px.get(start..end) {
            for &p in row {
                feed(&[p >> 4]);
            }
        }
    }
    h
}

/// Parse `wm size` output. An override (set by the user or a test) wins over
/// the physical size.
pub fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    fn one(value: &str) -> Option<(u32, u32)> {
        let (w, h) = value.trim().split_once(['x', 'X'])?;
        let w = w.trim().parse().ok()?;
        let h = h.trim().parse().ok()?;
        (w > 0 && h > 0).then_some((w, h))
    }
    let mut physical = None;
    let mut over = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("Override size:") {
            over = one(v).or(over);
        } else if let Some(v) = line.strip_prefix("Physical size:") {
            physical = one(v).or(physical);
        }
    }
    over.or(physical)
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Device>>> = const { RefCell::new(None) };
}

/// Set the device this thread's `open "App"` and input paths act on.
pub fn set_current(dev: Arc<Device>) {
    CURRENT.with(|c| *c.borrow_mut() = Some(dev));
}

/// The current thread's device, if any.
pub fn current() -> Option<Arc<Device>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Clear the thread-local (tests and thread shutdown).
pub fn clear_current() {
    CURRENT.with(|c| *c.borrow_mut() = None);
}

/// `ProcessProbe` for the stand-in binding: the device exists while the last
/// boot id read (`Shared.boot_id_now`) still matches the one the binding was
/// built from. Capture re-reads the boot id after each reconnect and records
/// it in `Shared`; when it changes, `grab` ends the session with
/// `capture_ended: device rebooted`.
pub struct BootProbe(pub Arc<Device>);

impl ProcessProbe for BootProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        if pid != self.0.binding.pid {
            return None;
        }
        let matches = self.0.shared().boot_id_now.as_deref() == Some(self.0.boot_id.as_str());
        matches.then_some(self.0.binding.start_time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumb(w: u32, h: u32, px: Vec<u8>) -> Thumb {
        Thumb { w, h, px }
    }

    #[test]
    fn fnv_matches_the_standard_vectors() {
        assert_eq!(fnv1a(b""), 0x811c9dc5);
        assert_eq!(fnv1a(b"a"), 0xe40c292c);
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
    }

    #[test]
    fn the_stand_in_binding_is_stable_per_serial_and_boot() {
        let a = stand_in_binding("100.68.242.35:5555", "boot-a");
        assert_eq!(a, stand_in_binding("100.68.242.35:5555", "boot-a"));
        assert_eq!(a.pid & 0xFFFF_0000, 0x4E34_0000);
        assert_ne!(a, stand_in_binding("100.68.242.35:5555", "boot-b"));
        assert_ne!(a, stand_in_binding("100.95.129.85:5555", "boot-a"));
    }

    #[test]
    fn node_at_returns_the_deepest_node_containing_the_point() {
        let leaf = UiNode {
            text: "leaf".into(),
            bounds: [20, 20, 40, 40],
            ..Default::default()
        };
        let other = UiNode {
            text: "other".into(),
            bounds: [100, 100, 120, 120],
            ..Default::default()
        };
        let root = UiNode {
            text: "root".into(),
            bounds: [0, 0, 200, 200],
            children: vec![leaf, other],
            ..Default::default()
        };
        let roots = vec![root];
        assert_eq!(node_at(&roots, 30, 30).unwrap().text, "leaf");
        assert_eq!(node_at(&roots, 110, 110).unwrap().text, "other");
        assert_eq!(node_at(&roots, 80, 80).unwrap().text, "root");
        assert!(node_at(&roots, 300, 300).is_none());
    }

    #[test]
    fn fingerprint_ignores_the_top_status_bar_strip() {
        let base = thumb(10, 100, vec![100; 1000]);
        let mut status_bar = base.clone();
        // The top 5% is five rows (y = 0..4); a ticking KB/s indicator
        // there must not invalidate the cached tree.
        status_bar.px[0] = 255;
        status_bar.px[49] = 0;
        assert_eq!(fingerprint("app/.Main", &base), fingerprint("app/.Main", &status_bar));
        let mut body = base.clone();
        body.px[50] = 255; // first row below the strip
        assert_ne!(fingerprint("app/.Main", &base), fingerprint("app/.Main", &body));
    }

    #[test]
    fn fingerprint_status_strip_covers_a_1600px_screen_status_bar() {
        // A 1600-px-tall screen has a 200-row 1/8-scale thumbnail: 5% is ten
        // rows (80 px), enough for the oppo and tab status bars.
        let base = thumb(1, 200, vec![100; 200]);
        let mut status_bar = base.clone();
        status_bar.px[9] = 255;
        assert_eq!(fingerprint("app/.Main", &base), fingerprint("app/.Main", &status_bar));
        let mut body = base.clone();
        body.px[10] = 255;
        assert_ne!(fingerprint("app/.Main", &base), fingerprint("app/.Main", &body));
    }

    #[test]
    fn fingerprint_tracks_focus_and_quantised_pixels() {
        let dark = thumb(2, 1, vec![0, 15]);
        let same_level = thumb(2, 1, vec![0, 15]);
        let brighter = thumb(2, 1, vec![0, 16]);
        assert_eq!(fingerprint("app/.Main", &dark), fingerprint("app/.Main", &same_level));
        assert_ne!(fingerprint("app/.Main", &dark), fingerprint("app/.Other", &dark));
        assert_ne!(fingerprint("app/.Main", &dark), fingerprint("app/.Main", &brighter));
        assert_eq!(dark.pixel(1, 0), Some(15));
        assert_eq!(dark.pixel(2, 0), None);
    }

    #[test]
    fn wm_size_prefers_an_override() {
        assert_eq!(parse_wm_size("Physical size: 2560x1600\n"), Some((2560, 1600)));
        assert_eq!(
            parse_wm_size("Physical size: 2560x1600\nOverride size: 1920x1080\n"),
            Some((1920, 1080))
        );
        assert_eq!(parse_wm_size("Physical size: 1080x1920\nOverride size: 0x0\n"), Some((1080, 1920)));
        assert_eq!(parse_wm_size("garbage"), None);
    }

    #[test]
    fn device_new_seeds_the_boot_id_probe() {
        let serial = format!("new-test-{}", std::process::id());
        let adb = Adb::with_runner(&serial, std::sync::Arc::new(crate::testing::FakeAdb::new()));
        let binding = stand_in_binding(&serial, "boot-7");
        let dev = Device::new("tab", DeviceConfig::default(), adb, binding, "boot-7".into());
        assert_eq!(dev.name, "tab");
        assert_eq!(dev.shared().boot_id_now.as_deref(), Some("boot-7"));
        assert_eq!(BootProbe(std::sync::Arc::new(dev)).start_time(binding.pid), Some(binding.start_time));
    }

    #[test]
    fn the_current_device_is_per_thread() {
        let serial = format!("test-{}", std::process::id());
        let adb = Adb::with_runner(&serial, std::sync::Arc::new(crate::testing::FakeAdb::new()));
        let dev = Arc::new(Device {
            name: "tab".into(),
            cfg: DeviceConfig::default(),
            adb,
            binding: stand_in_binding(&serial, "boot"),
            shared: Mutex::new(Shared {
                boot_id_now: Some("boot".into()),
                ..Shared::default()
            }),
            boot_id: "boot".into(),
        });
        clear_current();
        set_current(dev.clone());
        assert_eq!(current().unwrap().name, "tab");
        let handle = std::thread::spawn(|| current().is_none());
        assert!(handle.join().unwrap());
        clear_current();
        assert!(current().is_none());
        let probe = BootProbe(dev);
        assert_eq!(probe.start_time(probe.0.binding.pid), Some(probe.0.binding.start_time));
        assert_eq!(probe.start_time(probe.0.binding.pid.wrapping_add(1)), None);
        probe.0.shared().boot_id_now = Some("boot-2".into());
        assert_eq!(probe.start_time(probe.0.binding.pid), None);
        probe.0.shared().boot_id_now = None;
        assert_eq!(probe.start_time(probe.0.binding.pid), None);
    }
}
