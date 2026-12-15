//! The bound target's windows from KWin over D-Bus.
//!
//! `org.kde.KWin /WindowsRunner org.kde.krunner1.Match(query)` returns window
//! ids `0_{uuid}` for windows whose caption or app matches the query;
//! `org.kde.KWin /KWin org.kde.KWin.getWindowInfo(uuid)` returns one window's
//! pid, frame geometry (logical, global), state and app ids.
//!
//! Only windows that match the target's name are ever read, and only the
//! target pid's windows leave this module: other apps' names are not kept.

use std::collections::HashMap;
use std::sync::Mutex;

use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use zbus::zvariant::{OwnedValue, Value};

use crate::proc::ProcProbe;

#[derive(Debug, Clone, PartialEq)]
pub struct KwinWindow {
    /// `{xxxxxxxx-...}` as KWin writes it.
    pub uuid: String,
    pub pid: u32,
    /// Frame geometry `[x, y, w, h]`, logical global points (decorations included).
    pub rect: [f64; 4],
    pub minimized: bool,
    pub exclude_from_capture: bool,
    pub desktop_file: String,
    pub resource_class: String,
    /// Not in the work-package interface, additive: name matching needs the
    /// caption, and the current-desktop filter needs `desktops`.
    pub caption: String,
    /// Virtual desktop ids; empty means on all desktops.
    pub desktops: Vec<String>,
}

impl KwinWindow {
    /// The restore-token key part: desktop file, else resource class.
    pub fn app_id(&self) -> &str {
        if self.desktop_file.is_empty() { &self.resource_class } else { &self.desktop_file }
    }
    pub fn on_desktop(&self, current: Option<&str>) -> bool {
        match current {
            None => true,
            Some(c) => self.desktops.is_empty() || self.desktops.iter().any(|d| d == c),
        }
    }
}

fn unwrap_variant<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => unwrap_variant(inner),
        other => other,
    }
}

fn get_str(map: &HashMap<String, OwnedValue>, k: &str) -> Option<String> {
    match unwrap_variant(map.get(k)?) {
        Value::Str(s) => Some(s.to_string()),
        _ => None,
    }
}

fn get_f64(map: &HashMap<String, OwnedValue>, k: &str) -> Option<f64> {
    match unwrap_variant(map.get(k)?) {
        Value::F64(v) => Some(*v),
        Value::I32(v) => Some(*v as f64),
        Value::U32(v) => Some(*v as f64),
        Value::I64(v) => Some(*v as f64),
        _ => None,
    }
}

fn get_bool(map: &HashMap<String, OwnedValue>, k: &str) -> Option<bool> {
    match unwrap_variant(map.get(k)?) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn get_u32(map: &HashMap<String, OwnedValue>, k: &str) -> Option<u32> {
    match unwrap_variant(map.get(k)?) {
        Value::I32(v) => u32::try_from(*v).ok(),
        Value::U32(v) => Some(*v),
        Value::I64(v) => u32::try_from(*v).ok(),
        Value::U64(v) => u32::try_from(*v).ok(),
        _ => None,
    }
}

fn get_strs(map: &HashMap<String, OwnedValue>, k: &str) -> Vec<String> {
    match map.get(k).map(|v| unwrap_variant(v)) {
        Some(Value::Array(a)) => a
            .inner()
            .iter()
            .filter_map(|v| match unwrap_variant(v) {
                Value::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A `getWindowInfo` reply to a window. None when the window is unknown
/// (KWin returns an empty dict) or the reply lacks pid or geometry.
pub fn parse_window_info(map: &HashMap<String, OwnedValue>) -> Option<KwinWindow> {
    let uuid = get_str(map, "uuid")?;
    let pid = get_u32(map, "pid").filter(|p| *p > 0)?;
    let rect = [get_f64(map, "x")?, get_f64(map, "y")?, get_f64(map, "width")?, get_f64(map, "height")?];
    Some(KwinWindow {
        uuid,
        pid,
        rect,
        minimized: get_bool(map, "minimized").unwrap_or(false),
        // Unknown means "don't know"; treat as excluded only when KWin says so.
        exclude_from_capture: get_bool(map, "excludeFromCapture").unwrap_or(false),
        desktop_file: get_str(map, "desktopFile").unwrap_or_default(),
        resource_class: get_str(map, "resourceClass").unwrap_or_default(),
        caption: get_str(map, "caption").unwrap_or_default(),
        desktops: get_strs(map, "desktops"),
    })
}

/// `0_{uuid}` (a WindowsRunner match id) to `{uuid}`.
pub fn uuid_from_match_id(id: &str) -> Option<&str> {
    let u = id.split_once('_')?.1;
    (u.starts_with('{') && u.ends_with('}')).then_some(u)
}

/// How a window matches an app name, best first. None = no match.
pub fn name_match(w: &KwinWindow, app: &str) -> Option<u8> {
    let q = app.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let has = |s: &str| s.to_lowercase().contains(&q);
    if has(&w.desktop_file) || has(&w.resource_class) {
        Some(0)
    } else if has(&w.caption) {
        Some(1)
    } else {
        None
    }
}

/// The one pid an app name stands for. Windows that match by desktop file or
/// resource class win over caption matches; exactly one pid must remain.
pub fn pick_target_pid(windows: &[KwinWindow], app: &str) -> Result<u32, String> {
    let best = windows.iter().filter_map(|w| name_match(w, app)).min();
    let Some(best) = best else {
        return Err(format!("no window matches \"{app}\""));
    };
    let mut pids: Vec<u32> = windows.iter().filter(|w| name_match(w, app) == Some(best)).map(|w| w.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    match pids.as_slice() {
        [pid] => Ok(*pid),
        _ => Err(format!("\"{app}\" matches {} processes; Private mode needs exactly one", pids.len())),
    }
}

/// Which `WindowsRunner` match `open "App"` activates: the first window whose
/// desktop file or resource class names the app (captions do not count: a
/// document called "kcalc notes" in an editor is not KCalc).
pub fn pick_activation<'a>(rows: &'a [(String, KwinWindow)], app: &str) -> Option<&'a str> {
    rows.iter().find(|(_, w)| name_match(w, app) == Some(0)).map(|(id, _)| id.as_str())
}

/// Re-check of a Private-mode frame's source: the window must still exist,
/// belong to the bound pid, and that pid must still have the bound start
/// time. Anything else gives None, which makes the core FrameGuard stop.
pub fn owner_check(
    window: Option<&KwinWindow>,
    binding: TargetBinding,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> Option<TargetBinding> {
    let w = window?;
    (w.pid == binding.pid && start_time_of(w.pid) == Some(binding.start_time)).then_some(binding)
}

/// The app name each binding was resolved from (by `find_target`), so
/// `target_window_rects` can ask KWin for that app's windows again. KWin has
/// no "windows of pid" query; this keeps the lookup to the target's name.
static TARGET_NAMES: Mutex<Vec<(TargetBinding, String)>> = Mutex::new(Vec::new());

pub(crate) fn remember_target(binding: TargetBinding, app: &str) {
    let mut names = TARGET_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    names.retain(|(b, _)| *b != binding);
    names.push((binding, app.to_string()));
}

pub(crate) fn target_name(binding: TargetBinding) -> Option<String> {
    let names = TARGET_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    names.iter().find(|(b, _)| *b == binding).map(|(_, n)| n.clone())
}

// ------------------------------------------------------------------ D-Bus

fn bus() -> Result<zbus::blocking::Connection, String> {
    zbus::blocking::Connection::session().map_err(|e| format!("kwin: session bus: {e}"))
}

type MatchRow = (String, String, String, i32, f64, HashMap<String, OwnedValue>);

fn match_ids(conn: &zbus::blocking::Connection, query: &str) -> Result<Vec<String>, String> {
    let reply = conn
        .call_method(Some("org.kde.KWin"), "/WindowsRunner", Some("org.kde.krunner1"), "Match", &(query,))
        .map_err(|e| format!("kwin: WindowsRunner.Match: {e}"))?;
    let rows: Vec<MatchRow> = reply.body().deserialize().map_err(|e| format!("kwin: WindowsRunner.Match reply: {e}"))?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

fn info(conn: &zbus::blocking::Connection, uuid: &str) -> Result<Option<KwinWindow>, String> {
    let reply = conn
        .call_method(Some("org.kde.KWin"), "/KWin", Some("org.kde.KWin"), "getWindowInfo", &(uuid,))
        .map_err(|e| format!("kwin: getWindowInfo: {e}"))?;
    let map: HashMap<String, OwnedValue> = reply.body().deserialize().map_err(|e| format!("kwin: getWindowInfo reply: {e}"))?;
    Ok(parse_window_info(&map))
}

/// The current virtual desktop id, if KWin tells.
pub fn current_desktop() -> Option<String> {
    let conn = bus().ok()?;
    let p = zbus::blocking::Proxy::new(&conn, "org.kde.KWin", "/VirtualDesktopManager", "org.kde.KWin.VirtualDesktopManager").ok()?;
    p.get_property::<String>("current").ok()
}

/// Windows WindowsRunner matches for `query`, with their KWin info. These
/// may belong to any app whose caption matches: callers filter by pid.
pub fn windows_matching(query: &str) -> Result<Vec<KwinWindow>, String> {
    let conn = bus()?;
    let mut out = Vec::new();
    for id in match_ids(&conn, query)? {
        let Some(uuid) = uuid_from_match_id(&id) else { continue };
        if out.iter().any(|w: &KwinWindow| w.uuid == uuid) {
            continue;
        }
        if let Some(w) = info(&conn, uuid)? {
            out.push(w);
        }
    }
    Ok(out)
}

/// Bring a running app's window forward (KWin's WindowsRunner "Activate
/// running window"). Ok(false) when the app has no window.
pub fn activate_app(app: &str) -> Result<bool, String> {
    let conn = bus()?;
    let mut rows = Vec::new();
    for id in match_ids(&conn, app)? {
        let Some(uuid) = uuid_from_match_id(&id) else { continue };
        if let Some(w) = info(&conn, uuid)? {
            rows.push((id, w));
        }
    }
    let Some(id) = pick_activation(&rows, app) else { return Ok(false) };
    conn.call_method(Some("org.kde.KWin"), "/WindowsRunner", Some("org.kde.krunner1"), "Run", &(id, ""))
        .map_err(|e| format!("kwin: WindowsRunner.Run: {e}"))?;
    Ok(true)
}

/// One window by uuid; Ok(None) when KWin no longer knows it.
pub fn window(uuid: &str) -> Result<Option<KwinWindow>, String> {
    info(&bus()?, uuid)
}

/// The bound target's windows (pid and start time checked), not minimized
/// and on the current desktop. `require_capturable` also drops windows marked
/// excludeFromCapture.
pub fn target_windows(binding: TargetBinding, require_capturable: bool) -> Vec<KwinWindow> {
    let Some(name) = target_name(binding) else { return Vec::new() };
    if ProcProbe.start_time(binding.pid) != Some(binding.start_time) {
        return Vec::new();
    }
    let desk = current_desktop();
    windows_matching(&name)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.pid == binding.pid && !w.minimized && w.on_desktop(desk.as_deref()))
        .filter(|w| !(require_capturable && w.exclude_from_capture))
        .collect()
}

/// Global logical frame rects of the target's windows, for AT-SPI placement.
/// Empty when the binding was not made by `find_target` in this process.
pub fn target_window_rects(binding: TargetBinding) -> Vec<[f64; 4]> {
    target_windows(binding, false).into_iter().map(|w| w.rect).collect()
}
