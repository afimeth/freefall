//! Opt-in drive-mode fallback: a virtual device on `/dev/uinput`. Selected
//! only by an explicit backend choice (`--input-backend uinput`).
//!
//! Why it is not the default: it needs write access to `/dev/uinput`, it
//! bypasses the compositor's consent dialog and "being controlled"
//! indicator, and it can only type what a US keyboard types. Text that is
//! not plain ASCII is refused. ydotool is not used: it is the same uinput
//! access plus a root daemon and a shared, unauthenticated socket.
//!
//! The device: an absolute pointer whose ABS_X/ABS_Y span the union of all
//! displays in logical points, the three buttons, a wheel, and the keys of a
//! US layout. Event encoding is pure ([`events`], [`encode`]) and tested
//! without opening the device.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;

use freefall_client_core::plan::PlannedEvent;

use super::DriveSink;
use super::keymap::{self, KEY_LEFTSHIFT};
use super::portal_rd::scroll_steps;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

/// One `struct input_event` without its timestamp (the kernel stamps it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Event(RawEvent),
    Sleep(u64),
}

const fn ev(kind: u16, code: u16, value: i32) -> Step {
    Step::Event(RawEvent { kind, code, value })
}
const SYN: Step = ev(EV_SYN, SYN_REPORT, 0);

/// `[x, y, w, h]` of the union of all displays, logical points.
pub type Bounds = [f64; 4];

/// The ABS range for one axis: 0 ..= ceil(len) - 1.
pub fn abs_max(len: f64) -> i32 {
    (len.ceil() as i32 - 1).max(0)
}

fn abs_value(p: f64, origin: f64, len: f64) -> Result<i32, String> {
    let v = (p - origin).floor();
    if !v.is_finite() || v < 0.0 || v > abs_max(len) as f64 {
        return Err("bad_command: point is outside every display".into());
    }
    Ok(v as i32)
}

fn key_steps(out: &mut Vec<Step>, code: u16, shift: bool, down: bool) {
    if down {
        if shift {
            out.push(ev(EV_KEY, KEY_LEFTSHIFT, 1));
        }
        out.push(ev(EV_KEY, code, 1));
    } else {
        out.push(ev(EV_KEY, code, 0));
        if shift {
            out.push(ev(EV_KEY, KEY_LEFTSHIFT, 0));
        }
    }
    out.push(SYN);
}

/// Planned events to uinput events. The whole batch is checked first.
pub fn events(planned: &[PlannedEvent], bounds: Bounds) -> Result<Vec<Step>, String> {
    let mut out = Vec::new();
    for e in planned {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                out.push(ev(EV_ABS, ABS_X, abs_value(*x, bounds[0], bounds[2])?));
                out.push(ev(EV_ABS, ABS_Y, abs_value(*y, bounds[1], bounds[3])?));
                out.push(SYN);
            }
            PlannedEvent::MouseDown { button } | PlannedEvent::MouseUp { button } => {
                let down = matches!(e, PlannedEvent::MouseDown { .. });
                out.push(ev(EV_KEY, keymap::evdev_button(*button) as u16, down as i32));
                out.push(SYN);
            }
            PlannedEvent::Scroll { dx, dy } => {
                // REL_WHEEL positive scrolls up, REL_HWHEEL positive right.
                let (v, h) = (scroll_steps(*dy)?, scroll_steps(*dx)?);
                if v != 0 {
                    out.push(ev(EV_REL, REL_WHEEL, -v));
                }
                if h != 0 {
                    out.push(ev(EV_REL, REL_HWHEEL, h));
                }
                if v != 0 || h != 0 {
                    out.push(SYN);
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let (code, shift) =
                    keymap::evdev_key_shift(key).ok_or_else(|| format!("bad_command: unknown key {key}"))?;
                key_steps(&mut out, code, shift, matches!(e, PlannedEvent::KeyDown { .. }));
            }
            PlannedEvent::Unicode { text } => {
                for c in text.chars() {
                    let (code, shift) = keymap::us_char(c)
                        .filter(|_| c.is_ascii())
                        .ok_or("bad_command: unicode needs the portal backend")?;
                    key_steps(&mut out, code, shift, true);
                    key_steps(&mut out, code, shift, false);
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Step::Sleep(*ms)),
        }
    }
    Ok(out)
}

/// The bytes of one `struct input_event` (zero timestamp; the kernel sets it).
pub fn encode(e: &RawEvent) -> Vec<u8> {
    let tv = std::mem::size_of::<libc::timeval>();
    let mut b = vec![0u8; tv];
    b.extend_from_slice(&e.kind.to_ne_bytes());
    b.extend_from_slice(&e.code.to_ne_bytes());
    b.extend_from_slice(&e.value.to_ne_bytes());
    debug_assert_eq!(b.len(), std::mem::size_of::<libc::input_event>());
    b
}

/// The union of the enabled outputs in `kscreen-doctor -j`, logical points.
pub fn union_from_kscreen_json(json: &str) -> Result<Bounds, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("kscreen-doctor: {e}"))?;
    let outputs = v.get("outputs").and_then(|o| o.as_array()).ok_or("kscreen-doctor: no outputs")?;
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for o in outputs {
        if !(o["enabled"].as_bool().unwrap_or(false) && o["connected"].as_bool().unwrap_or(false)) {
            continue;
        }
        let (px, py) = (o["pos"]["x"].as_f64().unwrap_or(0.0), o["pos"]["y"].as_f64().unwrap_or(0.0));
        let (mut w, mut h) = (
            o["size"]["width"].as_f64().ok_or("kscreen-doctor: output without size")?,
            o["size"]["height"].as_f64().ok_or("kscreen-doctor: output without size")?,
        );
        // rotation: 1 none, 2 left, 4 inverted, 8 right.
        if matches!(o["rotation"].as_i64(), Some(2) | Some(8)) {
            std::mem::swap(&mut w, &mut h);
        }
        let scale = o["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
        let (w, h) = (w / scale, h / scale);
        x0 = x0.min(px);
        y0 = y0.min(py);
        x1 = x1.max(px + w);
        y1 = y1.max(py + h);
    }
    if x0 > x1 {
        return Err("kscreen-doctor: no enabled output".into());
    }
    Ok([x0, y0, x1 - x0, y1 - y0])
}

// ioctl numbers from <linux/uinput.h>.
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503; // _IOW('U', 3, struct uinput_setup) (92 bytes)
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504; // _IOW('U', 4, struct uinput_abs_setup) (28 bytes)
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// The virtual device. Dropping it destroys the device.
pub struct UinputSink {
    file: File,
    bounds: Bounds,
}

fn ioctl_int(fd: i32, req: libc::c_ulong, arg: libc::c_int) -> Result<(), String> {
    // SAFETY: plain integer-argument uinput ioctls on an open uinput fd.
    if unsafe { libc::ioctl(fd, req as _, arg) } < 0 {
        return Err(format!("uinput ioctl {req:#x}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

impl UinputSink {
    /// Open with the display union from `kscreen-doctor -j`.
    pub fn open_for_displays() -> Result<Self, String> {
        let out = std::process::Command::new("kscreen-doctor")
            .arg("-j")
            .output()
            .map_err(|e| format!("uinput needs the display layout from kscreen-doctor: {e}"))?;
        Self::open(union_from_kscreen_json(&String::from_utf8_lossy(&out.stdout))?)
    }

    pub fn open(bounds: Bounds) -> Result<Self, String> {
        let file = OpenOptions::new().write(true).open("/dev/uinput").map_err(|e| {
            format!("cannot open /dev/uinput ({e}); it needs membership in its group, or use the portal backend")
        })?;
        let fd = file.as_raw_fd();
        for bit in [EV_SYN, EV_KEY, EV_REL, EV_ABS] {
            ioctl_int(fd, UI_SET_EVBIT, bit as i32)?;
        }
        for code in keymap::all_evdev_keys().into_iter().map(u32::from).chain([0x110, 0x111, 0x112]) {
            ioctl_int(fd, UI_SET_KEYBIT, code as i32)?;
        }
        for code in [REL_WHEEL, REL_HWHEEL] {
            ioctl_int(fd, UI_SET_RELBIT, code as i32)?;
        }
        for (code, len) in [(ABS_X, bounds[2]), (ABS_Y, bounds[3])] {
            ioctl_int(fd, UI_SET_ABSBIT, code as i32)?;
            let abs = UinputAbsSetup { code, _pad: 0, value: 0, minimum: 0, maximum: abs_max(len), fuzz: 0, flat: 0, resolution: 0 };
            // SAFETY: UI_ABS_SETUP takes a pointer to struct uinput_abs_setup.
            if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &abs as *const UinputAbsSetup) } < 0 {
                return Err(format!("uinput abs setup: {}", std::io::Error::last_os_error()));
            }
        }
        let mut name = [0u8; 80];
        let label = b"freefall virtual input";
        name[..label.len()].copy_from_slice(label);
        let setup = UinputSetup { bustype: 0x06 /* BUS_VIRTUAL */, vendor: 0, product: 0, version: 1, name, ff_effects_max: 0 };
        // SAFETY: UI_DEV_SETUP takes a pointer to struct uinput_setup.
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup as *const UinputSetup) } < 0 {
            return Err(format!("uinput setup: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: no-argument ioctl.
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
            return Err(format!("uinput create: {}", std::io::Error::last_os_error()));
        }
        // Give the compositor a moment to pick the new device up.
        std::thread::sleep(Duration::from_millis(300));
        Ok(UinputSink { file, bounds })
    }
}

impl DriveSink for UinputSink {
    fn send(&mut self, planned: &[PlannedEvent]) -> Result<(), String> {
        for step in events(planned, self.bounds)? {
            match step {
                Step::Event(e) => self.file.write_all(&encode(&e)).map_err(|e| format!("uinput write: {e}"))?,
                Step::Sleep(ms) => std::thread::sleep(Duration::from_millis(ms)),
            }
        }
        Ok(())
    }
}

impl Drop for UinputSink {
    fn drop(&mut self) {
        // SAFETY: no-argument ioctl on our own fd.
        unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel() {
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
    }
}
