//! Control-only scrcpy-server client.
//!
//! Owns one lazily started server per device, encodes the scrcpy control
//! messages byte-for-byte, and handles the idle stop, the one restart attempt
//! on a broken socket and the session-wide adb-input fallback.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::device::Device;

pub const REMOTE_SERVER: &str = "/data/local/tmp/scrcpy-server.jar";
pub const SERVER_CLASS: &str = "com.genymobile.scrcpy.Server";
pub const DEFAULT_VERSION: &str = "5.1";
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub const INJECT_KEYCODE: u8 = 0;
pub const INJECT_TEXT: u8 = 1;
pub const INJECT_TOUCH_EVENT: u8 = 2;
pub const INJECT_SCROLL_EVENT: u8 = 3;
pub const SET_CLIPBOARD: u8 = 9;

pub const ACTION_DOWN: u8 = 0;
pub const ACTION_UP: u8 = 1;
pub const ACTION_MOVE: u8 = 2;

/// `AMOTION_EVENT_POINTER_ID_GENERIC_FINGER` as a signed -2 in the 64-bit field.
pub const POINTER_GENERIC: u64 = 0xffff_ffff_ffff_fffe;
pub const PRESSURE_DOWN: u16 = 0xffff;
pub const PRESSURE_UP: u16 = 0;
/// Fixed-point value for one scroll wheel unit.
///
/// scrcpy 5.1's control_msg.c accepts hscroll/vscroll in [-16, 16] wheel
/// units and normalizes them to i16 fixed point by dividing by 16 (then
/// multiplying by 2^15), so one unit is 0x7fff / 16, i.e. 0x0800.
pub const SCROLL_ONE: i16 = 0x0800;
/// Maximum number of wheel units scrcpy accepts in one scroll event.
pub const SCROLL_UNITS_PER_EVENT: i64 = 16;
pub const MAX_TEXT_BYTES: usize = 300;
/// SET_CLIPBOARD payload cap: scrcpy's 256 KiB message limit minus the
/// 1-byte type, 8-byte sequence, 1-byte paste flag and 4-byte length.
pub const MAX_CLIPBOARD_BYTES: usize = (1 << 18) - 14;

/// Encode a number of scroll wheel units as scrcpy's i16 fixed point.
/// Values beyond scrcpy's [-16, 16] range saturate to that range.
pub fn scroll_fixed(steps: i64) -> i16 {
    let s = steps.clamp(-SCROLL_UNITS_PER_EVENT, SCROLL_UNITS_PER_EVENT);
    if s == SCROLL_UNITS_PER_EVENT {
        i16::MAX
    } else if s == -SCROLL_UNITS_PER_EVENT {
        i16::MIN
    } else {
        (s * i64::from(SCROLL_ONE)) as i16
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    Keycode { action: u8, keycode: u32, repeat: u32, meta: u32 },
    Text(String),
    Touch { action: u8, pointer: u64, x: i32, y: i32, w: u16, h: u16, pressure: u16, action_button: u32, buttons: u32 },
    Scroll { x: i32, y: i32, w: u16, h: u16, hscroll: i16, vscroll: i16, buttons: u32 },
    Clipboard { sequence: u64, paste: bool, text: String },
}

pub fn keycode_message(action: u8, keycode: u32, repeat: u32, meta: u32) -> ControlMessage {
    ControlMessage::Keycode { action, keycode, repeat, meta }
}

pub fn touch_message(action: u8, x: i32, y: i32, w: u16, h: u16) -> ControlMessage {
    ControlMessage::Touch {
        action,
        pointer: POINTER_GENERIC,
        x,
        y,
        w,
        h,
        pressure: if action == ACTION_UP { PRESSURE_UP } else { PRESSURE_DOWN },
        action_button: 0,
        buttons: 0,
    }
}

pub fn scroll_message(x: i32, y: i32, w: u16, h: u16, hscroll: i16, vscroll: i16) -> ControlMessage {
    ControlMessage::Scroll { x, y, w, h, hscroll, vscroll, buttons: 0 }
}

pub fn clipboard_message(sequence: u64, text: &str) -> ControlMessage {
    ControlMessage::Clipboard { sequence, paste: true, text: text.to_string() }
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn put_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// Encode one control message in the scrcpy 5.1 wire format.
pub fn encode(msg: &ControlMessage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match msg {
        ControlMessage::Keycode { action, keycode, repeat, meta } => {
            out.push(INJECT_KEYCODE);
            out.push(*action);
            put_u32(&mut out, *keycode);
            put_u32(&mut out, *repeat);
            put_u32(&mut out, *meta);
        }
        ControlMessage::Text(text) => {
            if text.len() > MAX_TEXT_BYTES {
                return Err("input_unavailable: text chunk too long".into());
            }
            out.push(INJECT_TEXT);
            put_u32(&mut out, text.len() as u32);
            out.extend_from_slice(text.as_bytes());
        }
        ControlMessage::Touch { action, pointer, x, y, w, h, pressure, action_button, buttons } => {
            out.push(INJECT_TOUCH_EVENT);
            out.push(*action);
            put_u64(&mut out, *pointer);
            put_i32(&mut out, *x);
            put_i32(&mut out, *y);
            put_u16(&mut out, *w);
            put_u16(&mut out, *h);
            put_u16(&mut out, *pressure);
            put_u32(&mut out, *action_button);
            put_u32(&mut out, *buttons);
        }
        ControlMessage::Scroll { x, y, w, h, hscroll, vscroll, buttons } => {
            out.push(INJECT_SCROLL_EVENT);
            put_i32(&mut out, *x);
            put_i32(&mut out, *y);
            put_u16(&mut out, *w);
            put_u16(&mut out, *h);
            put_i16(&mut out, *hscroll);
            put_i16(&mut out, *vscroll);
            put_u32(&mut out, *buttons);
        }
        ControlMessage::Clipboard { sequence, paste, text } => {
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err("text_unsupported".into());
            }
            out.push(SET_CLIPBOARD);
            put_u64(&mut out, *sequence);
            out.push(u8::from(*paste));
            put_u32(&mut out, text.len() as u32);
            out.extend_from_slice(text.as_bytes());
        }
    }
    Ok(out)
}

/// The `app_process` command line that starts a control-only server.
pub fn server_shell_command(version: &str, scid: &str) -> String {
    format!(
        "CLASSPATH={REMOTE_SERVER} app_process / {SERVER_CLASS} {version} scid={scid} \
         tunnel_forward=true video=false audio=false control=true \
         send_device_meta=false send_dummy_byte=true cleanup=true power_on=false"
    )
}

/// The one-shot `app_process` command line that lists installable apps.
pub fn list_apps_shell_command(version: &str, scid: &str) -> String {
    format!(
        "CLASSPATH={REMOTE_SERVER} app_process / {SERVER_CLASS} {version} scid={scid} \
         tunnel_forward=false video=false audio=false control=false list_apps=true cleanup=true power_on=false"
    )
}

fn is_package_token(s: &str) -> bool {
    s.contains('.')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

/// Parse `scrcpy-server list_apps=true` output into `(label, package)` pairs.
/// Handles `* Label  pkg`, `- Label  pkg` and wrapped label/package lines.
pub fn parse_list_apps(output: &str) -> Vec<(String, String)> {
    let mut apps = Vec::new();
    let mut pending: Option<String> = None;
    for raw in output.lines() {
        let line = raw.trim_end_matches('\r').trim_end();
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            if let Some(prev) = pending.take() {
                // A bullet with no package before another bullet: keep it only if
                // the next line names a package.
                let _ = prev;
            }
            let rest = rest.trim();
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if let Some(last) = parts.last()
                && is_package_token(last)
            {
                let label = parts[..parts.len() - 1].join(" ");
                if !label.is_empty() {
                    apps.push((label, last.to_string()));
                    continue;
                }
            }
            if !rest.is_empty() {
                pending = Some(rest.to_string());
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some(label) = pending.take() {
            let tok = trimmed.split_whitespace().next().unwrap_or("");
            if is_package_token(tok) {
                apps.push((label, tok.to_string()));
            }
        }
    }
    apps
}

struct ServerHandle {
    child: Child,
    stream: TcpStream,
    port: u16,
    adb: crate::adb::Adb,
    last_used: Instant,
}

#[derive(Default)]
struct DeviceState {
    server: Option<ServerHandle>,
    restarted: bool,
    fallback: bool,
    list_apps: Option<Vec<(String, String)>>,
    generation: u64,
    clipboard_seq: u64,
}

type StateMap = Mutex<HashMap<String, Arc<Mutex<DeviceState>>>>;
static STATES: OnceLock<StateMap> = OnceLock::new();
static SCID_COUNTER: AtomicU64 = AtomicU64::new(1);
/// Set by [`shutdown_all`] so a device thread that was mid-start cannot launch
/// a new scrcpy server (and leave its adb forward/child behind) after the
/// final stop pass.
static STOPPING: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// Per-test override so the shutdown test never flips the process-global
    /// flag while other lib tests call `send` in parallel.
    static TEST_STOPPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn is_stopping() -> bool {
    #[cfg(test)]
    if TEST_STOPPING.with(|c| c.get()) {
        return true;
    }
    STOPPING.load(Ordering::SeqCst)
}

#[cfg(test)]
struct StoppingForTest;

#[cfg(test)]
impl StoppingForTest {
    fn enter() -> Self {
        TEST_STOPPING.with(|c| c.set(true));
        StoppingForTest
    }
}

#[cfg(test)]
impl Drop for StoppingForTest {
    fn drop(&mut self) {
        TEST_STOPPING.with(|c| c.set(false));
    }
}

fn states() -> &'static StateMap {
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per-device state slot. The global map lock is only taken to look up or
/// create the slot; all device I/O happens under the per-device lock.
fn device_slot(serial: &str) -> Arc<Mutex<DeviceState>> {
    let mut map = states().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(serial.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(DeviceState::default())))
        .clone()
}

fn existing_slot(serial: &str) -> Option<Arc<Mutex<DeviceState>>> {
    states().lock().unwrap_or_else(|e| e.into_inner()).get(serial).cloned()
}

fn with_device<R>(serial: &str, f: impl FnOnce(&mut DeviceState) -> R) -> R {
    let slot = device_slot(serial);
    let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut st)
}

fn random_scid(serial: &str) -> String {
    let n = SCID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in serial.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let v = (t ^ h.rotate_left(17) ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15)) & 0x7fff_ffff;
    format!("{v:08x}")
}

fn free_port() -> Result<u16, String> {
    let l = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("input_unavailable: no local port ({e})"))?;
    l.local_addr().map(|a| a.port()).map_err(|e| format!("input_unavailable: no local port ({e})"))
}

fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn write_server(server: &mut ServerHandle, bytes: &[u8]) -> bool {
    match server.stream.write_all(bytes).and_then(|_| server.stream.flush()) {
        Ok(()) => {
            server.last_used = Instant::now();
            true
        }
        Err(_) => false,
    }
}

fn stop_server(mut server: ServerHandle) {
    let _ = server.stream.shutdown(Shutdown::Both);
    let _ = server.child.kill();
    let _ = server.child.wait();
    let _ = server.adb.forward_remove(server.port);
}

fn spawn_watchdog(serial: String, generation: u64) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(5));
        let Some(slot) = existing_slot(&serial) else { return };
        let expired: Option<ServerHandle> = {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation != generation {
                return;
            }
            let Some(server) = st.server.as_ref() else { return };
            if server.last_used.elapsed() >= IDLE_TIMEOUT {
                st.server.take()
            } else {
                None
            }
        };
        if let Some(server) = expired {
            stop_server(server);
            return;
        }
    });
}

enum StartError {
    Version(String),
    Unavailable(String),
}

impl StartError {
    fn is_version(&self) -> bool {
        matches!(self, StartError::Version(_))
    }
    fn into_message(self) -> String {
        match self {
            StartError::Version(e) | StartError::Unavailable(e) => e,
        }
    }
}

fn stderr_is_version_mismatch(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("does not match the client") || (s.contains("server version") && s.contains("client"))
}

fn start_server(dev: &Device) -> Result<ServerHandle, StartError> {
    if is_stopping() {
        return Err(StartError::Unavailable("input_unavailable: stopping".into()));
    }
    let version = dev.cfg.scrcpy_version.as_str();
    if !valid_version(version) {
        return Err(StartError::Version("input_unavailable: scrcpy version".into()));
    }
    let serial = dev.adb.serial().to_string();
    let scid = random_scid(&serial);
    let port = free_port().map_err(StartError::Unavailable)?;
    dev.adb
        .push(Path::new(&dev.cfg.scrcpy_server), REMOTE_SERVER)
        .map_err(StartError::Unavailable)?;
    let cmd = server_shell_command(version, &scid);
    let stderr_path = format!("/data/local/tmp/scrcpy-{scid}.err");
    let shell_cmd = format!("{cmd} 2>{stderr_path}");
    let mut child = dev.adb.spawn_shell(&shell_cmd).map_err(StartError::Unavailable)?;
    if let Err(e) = dev.adb.forward(port, &format!("localabstract:scrcpy_{scid}")) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = dev.adb.shell(&format!("rm -f {stderr_path}"), Duration::from_secs(2));
        return Err(StartError::Unavailable(e));
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut connected = None;
    let mut exited = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = remaining.min(Duration::from_millis(200));
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let mut dummy = [0u8; 1];
        let mut got_dummy = false;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
            let _ = stream.set_read_timeout(Some(left.min(Duration::from_millis(200))));
            match stream.read_exact(&mut dummy) {
                Ok(()) => {
                    got_dummy = true;
                    break;
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        exited = true;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if got_dummy {
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_nodelay(true);
            connected = Some(stream);
            break;
        }
        if exited {
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            exited = true;
            break;
        }
    }
    let Some(stream) = connected else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = dev.adb.forward_remove(port);
        let stderr = if exited {
            dev.adb
                .shell(&format!("cat {stderr_path}"), Duration::from_secs(2))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let _ = dev.adb.shell(&format!("rm -f {stderr_path}"), Duration::from_secs(2));
        if exited && stderr_is_version_mismatch(&stderr) {
            return Err(StartError::Version("input_unavailable: scrcpy version".into()));
        }
        if exited {
            return Err(StartError::Unavailable("input_unavailable: scrcpy server exited".into()));
        }
        return Err(StartError::Unavailable("input_unavailable: scrcpy server did not start".into()));
    };
    let _ = dev.adb.shell(&format!("rm -f {stderr_path}"), Duration::from_secs(2));
    Ok(ServerHandle { child, stream, port, adb: dev.adb.clone(), last_used: Instant::now() })
}

/// Whether this device is in the session-wide adb-input fallback mode.
pub fn is_fallback(dev: &Device) -> bool {
    let serial = dev.adb.serial().to_string();
    let Some(slot) = existing_slot(&serial) else { return false };
    let st = slot.lock().unwrap_or_else(|e| e.into_inner());
    st.fallback
}

fn try_send_locked(dev: &Device, serial: &str, st: &mut DeviceState, bytes: &[u8]) -> Result<bool, String> {
    if is_stopping() {
        return Err("input_unavailable: stopping".into());
    }
    if st.fallback {
        return Ok(false);
    }
    if st.server.is_none() {
        match start_server(dev) {
            Ok(mut server) => {
                if write_server(&mut server, bytes) {
                    st.generation += 1;
                    let generation = st.generation;
                    st.server = Some(server);
                    spawn_watchdog(serial.to_string(), generation);
                    return Ok(true);
                }
                stop_server(server);
                // Startup succeeded but the socket broke on the first write:
                // fall through to the single restart attempt below.
            }
            Err(e) => {
                if e.is_version() {
                    return Err(e.into_message());
                }
                if !st.restarted {
                    st.restarted = true;
                    match start_server(dev) {
                        Ok(mut server) => {
                            if write_server(&mut server, bytes) {
                                st.generation += 1;
                                let generation = st.generation;
                                st.server = Some(server);
                                spawn_watchdog(serial.to_string(), generation);
                                return Ok(true);
                            }
                            stop_server(server);
                        }
                        Err(e) => {
                            if e.is_version() {
                                return Err(e.into_message());
                            }
                        }
                    }
                }
                st.fallback = true;
                return Ok(false);
            }
        }
    }
    if let Some(server) = st.server.as_mut()
        && write_server(server, bytes)
    {
        return Ok(true);
    }
    // Broken socket: stop it, try one restart, else fall back for this session.
    if let Some(server) = st.server.take() {
        stop_server(server);
    }
    if !st.restarted {
        st.restarted = true;
        match start_server(dev) {
            Ok(mut server) => {
                if write_server(&mut server, bytes) {
                    st.generation += 1;
                    let generation = st.generation;
                    st.server = Some(server);
                    spawn_watchdog(serial.to_string(), generation);
                    return Ok(true);
                }
                stop_server(server);
            }
            Err(e) => {
                if e.is_version() {
                    return Err(e.into_message());
                }
            }
        }
    }
    st.fallback = true;
    Ok(false)
}

/// Send one control message. `Ok(true)` means scrcpy sent it; `Ok(false)`
/// means the device is now in adb-input fallback mode; `Err` is a confirmed
/// version mismatch or an encoding error.
pub fn send(dev: &Device, msg: &ControlMessage) -> Result<bool, String> {
    let bytes = encode(msg)?;
    let serial = dev.adb.serial().to_string();
    let slot = device_slot(&serial);
    let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
    try_send_locked(dev, &serial, &mut st, &bytes)
}

/// Incrementing SET_CLIPBOARD sequence number for a device.
pub fn next_clipboard_sequence(dev: &Device) -> u64 {
    let serial = dev.adb.serial().to_string();
    with_device(&serial, |st| {
        st.clipboard_seq += 1;
        st.clipboard_seq
    })
}

/// Cached one-shot `list_apps=true` output for this session.
pub fn list_apps(dev: &Device) -> Result<Vec<(String, String)>, String> {
    let serial = dev.adb.serial().to_string();
    if let Some(cached) = existing_slot(&serial).and_then(|slot| {
        let st = slot.lock().unwrap_or_else(|e| e.into_inner());
        st.list_apps.clone()
    }) {
        return Ok(cached);
    }
    let version = dev.cfg.scrcpy_version.as_str();
    if !valid_version(version) {
        return Err("input_unavailable: scrcpy version".into());
    }
    dev.adb.push(Path::new(&dev.cfg.scrcpy_server), REMOTE_SERVER)?;
    let scid = random_scid(&serial);
    let cmd = list_apps_shell_command(version, &scid);
    let out = dev
        .adb
        .shell(&cmd, Duration::from_secs(30))
        .map_err(|e| format!("input_unavailable: {e}"))?;
    let apps = parse_list_apps(&out);
    with_device(&serial, |st| {
        st.list_apps = Some(apps.clone());
    });
    Ok(apps)
}

/// Stop the server for one device and forget its session state.
pub fn stop(dev: &Device) {
    stop_serial(dev.adb.serial());
}

/// Stop the server for one adb serial and forget its session state.
pub fn stop_serial(serial: &str) {
    let serial = serial.to_string();
    let slot = states().lock().unwrap_or_else(|e| e.into_inner()).remove(&serial);
    if let Some(slot) = slot {
        let server = {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            st.server.take()
        };
        if let Some(server) = server {
            stop_server(server);
        }
    }
}

/// Stop every server this process started and remove their forwards.
pub fn stop_all() {
    let all = std::mem::take(&mut *states().lock().unwrap_or_else(|e| e.into_inner()));
    for (_, slot) in all {
        let server = {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            st.server.take()
        };
        if let Some(server) = server {
            stop_server(server);
        }
    }
}

/// Final process-shutdown pass: block new servers, then stop every one that
/// was already running or racing with this call. Any `start_server` that got
/// past the check while holding its device slot is still in the state map, so
/// `stop_all` waits for its lock and removes it.
pub fn shutdown_all() {
    STOPPING.store(true, Ordering::SeqCst);
    stop_all();
}

/// Test helper: put a device straight into the adb-input fallback mode.
#[doc(hidden)]
pub fn force_adb_input(dev: &Device) {
    let serial = dev.adb.serial().to_string();
    let server = with_device(&serial, |st| {
        st.fallback = true;
        st.server.take()
    });
    if let Some(server) = server {
        stop_server(server);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_keycode_text_touch_scroll_and_clipboard_exactly() {
        let key = encode(&keycode_message(ACTION_DOWN, 3, 0, 0)).unwrap();
        assert_eq!(key, vec![0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(key.len(), 14);

        let meta = encode(&keycode_message(ACTION_UP, 29, 1, 0x0001_1001)).unwrap();
        assert_eq!(meta.len(), 14);
        assert_eq!(&meta[0..2], &[0, 1]);
        assert_eq!(&meta[10..14], &[0x00, 0x01, 0x10, 0x01]);

        let text = encode(&ControlMessage::Text("hi".into())).unwrap();
        assert_eq!(text, b"\x01\x00\x00\x00\x02hi");

        let touch = encode(&touch_message(ACTION_DOWN, 100, 200, 1920, 1080)).unwrap();
        assert_eq!(touch.len(), 32);
        assert_eq!(&touch[0..2], &[2, 0]);
        assert_eq!(&touch[2..10], &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]);
        assert_eq!(&touch[10..14], &100i32.to_be_bytes());
        assert_eq!(&touch[14..18], &200i32.to_be_bytes());
        assert_eq!(&touch[18..22], &[0x07, 0x80, 0x04, 0x38]);
        assert_eq!(&touch[22..24], &0xffffu16.to_be_bytes());
        assert_eq!(&touch[24..28], &[0, 0, 0, 0]);
        assert_eq!(&touch[28..32], &[0, 0, 0, 0]);
        let up = encode(&touch_message(ACTION_UP, 100, 200, 1920, 1080)).unwrap();
        assert_eq!(&up[22..24], &[0, 0]);
        let mv = encode(&touch_message(ACTION_MOVE, 5, 6, 7, 8)).unwrap();
        assert_eq!(&mv[22..24], &[0xff, 0xff]);

        let scroll = encode(&scroll_message(10, 20, 1080, 1920, 0, scroll_fixed(1))).unwrap();
        assert_eq!(scroll.len(), 21);
        assert_eq!(scroll[0], 3);
        assert_eq!(&scroll[1..5], &10i32.to_be_bytes());
        assert_eq!(&scroll[5..9], &20i32.to_be_bytes());
        assert_eq!(&scroll[9..11], &1080u16.to_be_bytes());
        assert_eq!(&scroll[11..13], &1920u16.to_be_bytes());
        assert_eq!(&scroll[13..15], &[0, 0]);
        assert_eq!(&scroll[15..17], &0x0800i16.to_be_bytes());
        assert_eq!(&scroll[17..21], &[0, 0, 0, 0]);

        let clip = encode(&clipboard_message(7, "merhaba ç")).unwrap();
        assert_eq!(clip[0], 9);
        assert_eq!(&clip[1..9], &7u64.to_be_bytes());
        assert_eq!(clip[9], 1);
        let len = u32::from_be_bytes(clip[10..14].try_into().unwrap()) as usize;
        assert_eq!(len, "merhaba ç".len());
        assert_eq!(&clip[14..], "merhaba ç".as_bytes());
        assert!(encode(&ControlMessage::Text("x".repeat(301))).is_err());
        assert_eq!(
            encode(&clipboard_message(1, &"x".repeat(MAX_CLIPBOARD_BYTES + 1))),
            Err("text_unsupported".into())
        );
        assert!(encode(&clipboard_message(1, &"x".repeat(MAX_CLIPBOARD_BYTES))).is_ok());
    }

    #[test]
    fn stopping_flag_blocks_new_scrcpy_starts_before_touching_adb() {
        use crate::config::{DeviceConfig, Policy};
        use crate::device::{Device, Shared};
        use crate::testing::FakeAdb;
        use freefall_client_core::privacy::TargetBinding;

        let fake = Arc::new(FakeAdb::new());
        let dev = Device {
            name: "test".into(),
            cfg: DeviceConfig {
                serial: "scrcpy-stopping".into(),
                policy: Policy::Playground,
                ..DeviceConfig::default()
            },
            adb: fake.adb("scrcpy-stopping"),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared::default()),
            boot_id: "boot".into(),
        };
        let _stopping = StoppingForTest::enter();
        let msg = ControlMessage::Text("x".into());
        let res = send(&dev, &msg);
        assert_eq!(res, Err("input_unavailable: stopping".into()));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn scroll_fixed_point_uses_one_sixteenth_per_unit_and_saturates() {
        assert_eq!(SCROLL_ONE, 0x0800);
        assert_eq!(scroll_fixed(0), 0);
        assert_eq!(scroll_fixed(1), 0x0800);
        assert_eq!(scroll_fixed(-1), -0x0800);
        assert_eq!(scroll_fixed(10), 0x5000);
        assert_eq!(scroll_fixed(-10), -0x5000);
        assert_eq!(scroll_fixed(16), i16::MAX);
        assert_eq!(scroll_fixed(-16), i16::MIN);
        assert_eq!(scroll_fixed(100), i16::MAX);
        assert_eq!(scroll_fixed(-100), i16::MIN);
    }

    #[test]
    fn version_mismatch_comes_only_from_the_server_stderr() {
        assert!(stderr_is_version_mismatch(
            "The server version (5.1) does not match the client (5.2)"
        ));
        assert!(!stderr_is_version_mismatch(""));
        assert!(!stderr_is_version_mismatch("Injection permission denied"));
        assert!(!stderr_is_version_mismatch("Unable to start activity"));
    }

    #[test]
    fn commands_have_the_design_arguments() {
        let c = server_shell_command("5.1", "1a2b3c4d");
        for needle in [
            "CLASSPATH=/data/local/tmp/scrcpy-server.jar",
            "app_process / com.genymobile.scrcpy.Server 5.1",
            "scid=1a2b3c4d",
            "tunnel_forward=true",
            "video=false",
            "audio=false",
            "control=true",
            "send_device_meta=false",
            "send_dummy_byte=true",
            "cleanup=true",
            "power_on=false",
        ] {
            assert!(c.contains(needle), "missing {needle} in {c}");
        }
        let l = list_apps_shell_command("5.1", "1a2b3c4d");
        assert!(l.contains("list_apps=true"));
        assert!(l.contains("control=false"));
    }

    #[test]
    fn parses_list_apps_including_wrapped_labels() {
        let out = "[server] INFO: Device\n[server] List of apps:\n * Ayarlar                        com.android.settings\n - Artemis                        com.limelight.noir\n - Kamera Deliği İndirme İlerlemesi\n                                  eu.hxreborn.phdp\n";
        let apps = parse_list_apps(out);
        assert_eq!(
            apps,
            vec![
                ("Ayarlar".to_string(), "com.android.settings".to_string()),
                ("Artemis".to_string(), "com.limelight.noir".to_string()),
                ("Kamera Deliği İndirme İlerlemesi".to_string(), "eu.hxreborn.phdp".to_string()),
            ]
        );
    }

    #[test]
    fn scid_is_eight_hex_digits_and_in_range() {
        let s = random_scid("100.68.242.35:5555");
        assert_eq!(s.len(), 8);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(u32::from_str_radix(&s, 16).unwrap() < 0x8000_0000);
        assert_ne!(s, random_scid("100.68.242.35:5555"));
    }
}
