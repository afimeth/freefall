//! Drive-mode input through the xdg-desktop-portal RemoteDesktop interface.
//!
//! The session (on a thread it owns):
//!
//! 1. `CreateSession`
//! 2. `SelectDevices(KEYBOARD | POINTER, persist_mode = 2, restore_token)`
//! 3. `ScreenCast.SelectSources(MONITOR, multiple = true)` on the same
//!    session. Only for the stream ids and logical rectangles that
//!    `NotifyPointerMotionAbsolute` needs; the streams are never opened.
//! 4. `Start`, then the new restore token replaces the stored one.
//!
//! Planned events become portal calls through [`ops`], which is pure and
//! validates the whole batch before anything is posted.

use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use freefall_client_core::plan::PlannedEvent;

use super::keymap::{self, AXIS_HORIZONTAL, AXIS_VERTICAL};
use super::tokens::TokenStore;
use super::{DriveSink, locate};

/// One RemoteDesktop call.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// `NotifyPointerMotionAbsolute(stream, x, y)`, stream-local logical points.
    Motion { stream: u32, x: f64, y: f64 },
    /// `NotifyPointerButton(evdev code, pressed)`.
    Button { code: u32, pressed: bool },
    /// `NotifyPointerAxisDiscrete(axis, steps)`: vertical positive = down,
    /// horizontal positive = right.
    Axis { axis: u32, steps: i32 },
    /// `NotifyKeyboardKeysym(keysym, pressed)`.
    Keysym { sym: u32, pressed: bool },
    Sleep { ms: u64 },
}

/// Pixels per wheel step, as the brain's event planner uses
/// (`SCROLL_PX_PER_LINE` in `src/freefall/act/events.py`).
pub const SCROLL_PX_PER_STEP: i64 = 40;
const MAX_SCROLL_STEPS: i64 = 1000;

/// The brain's `scroll X Y DX DY` deltas are screenshot pixels, positive DY
/// scrolls down and positive DX scrolls right (the same meaning the Windows
/// port gives them after `events.py`). Steps round to the nearest line and a
/// non-zero delta moves at least one line.
pub fn scroll_steps(px: i64) -> Result<i32, String> {
    if px == 0 {
        return Ok(0);
    }
    let steps = (px as f64 / SCROLL_PX_PER_STEP as f64).round() as i64;
    let steps = if steps == 0 { px.signum() } else { steps };
    if steps.abs() > MAX_SCROLL_STEPS {
        return Err("bad_command: scroll distance too large".into());
    }
    Ok(steps as i32)
}

/// Planned events to portal calls. `streams` are `(node id, [x, y, w, h])`
/// in global logical points.
pub fn ops(events: &[PlannedEvent], streams: &[(u32, [f64; 4])]) -> Result<Vec<Op>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                let (stream, lx, ly) =
                    locate((*x, *y), streams).ok_or("bad_command: point is outside every shared display")?;
                out.push(Op::Motion { stream, x: lx, y: ly });
            }
            PlannedEvent::MouseDown { button } => out.push(Op::Button { code: keymap::evdev_button(*button), pressed: true }),
            PlannedEvent::MouseUp { button } => out.push(Op::Button { code: keymap::evdev_button(*button), pressed: false }),
            PlannedEvent::Scroll { dx, dy } => {
                let (v, h) = (scroll_steps(*dy)?, scroll_steps(*dx)?);
                if v != 0 {
                    out.push(Op::Axis { axis: AXIS_VERTICAL, steps: v });
                }
                if h != 0 {
                    out.push(Op::Axis { axis: AXIS_HORIZONTAL, steps: h });
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let sym = keymap::keysym(key).ok_or_else(|| format!("bad_command: unknown key {key}"))?;
                out.push(Op::Keysym { sym, pressed: matches!(e, PlannedEvent::KeyDown { .. }) });
            }
            PlannedEvent::Unicode { text } => {
                for c in text.chars() {
                    if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
                        return Err("bad_command: text has a control character".into());
                    }
                    let sym = keymap::unicode_keysym(c);
                    out.push(Op::Keysym { sym, pressed: true });
                    out.push(Op::Keysym { sym, pressed: false });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Op::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

/// What setup hands back: the shared monitor streams.
pub type Streams = Vec<(u32, [f64; 4])>;

enum Req {
    Ops(Vec<Op>, mpsc::Sender<Result<(), String>>),
}

/// A started RemoteDesktop session. Dropping it closes the session.
pub struct PortalSession {
    tx: Option<mpsc::Sender<Req>>,
    streams: Streams,
    thread: Option<JoinHandle<()>>,
}

fn host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "this machine".into())
}

impl PortalSession {
    /// Start the session. Shows KDE's consent dialog when there is no valid
    /// restore token and `interactive` is set; otherwise fails instead.
    pub fn start(token_dir: &Path, interactive: bool) -> Result<Self, String> {
        let store = TokenStore::new(token_dir);
        let token = store.load()?;
        if token.is_none() && !interactive {
            return Err(format!(
                "drive input needs a one-time approval on {}; run once with --interactive-approval",
                host()
            ));
        }
        let had_token = token.is_some();
        let (setup_tx, setup_rx) = mpsc::channel::<Result<Streams, String>>();
        let (tx, rx) = mpsc::channel::<Req>();
        let thread = std::thread::Builder::new()
            .name("freefall-remote-desktop".into())
            .spawn(move || portal_thread(store, token, setup_tx, rx))
            .map_err(|e| format!("remote desktop thread: {e}"))?;
        // With a valid token KDE answers at once; a dialog means the token
        // was not accepted.
        let wait = if interactive { Duration::from_secs(300) } else { Duration::from_secs(20) };
        match setup_rx.recv_timeout(wait) {
            Ok(Ok(streams)) => Ok(PortalSession { tx: Some(tx), streams, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                // The thread clears the token and closes the session when the
                // dialog finally answers.
                let _ = TokenStore::new(token_dir).save(None);
                Err(if had_token && !interactive {
                    format!("drive input needs a new approval on {} (the saved approval was not accepted)", host())
                } else {
                    "drive input: no answer from the remote desktop dialog".into()
                })
            }
        }
    }

    pub fn streams(&self) -> &[(u32, [f64; 4])] {
        &self.streams
    }
}

impl DriveSink for PortalSession {
    fn send(&mut self, events: &[PlannedEvent]) -> Result<(), String> {
        let ops = ops(events, &self.streams)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .as_ref()
            .ok_or("remote desktop session closed")?
            .send(Req::Ops(ops, reply_tx))
            .map_err(|_| "remote desktop session closed")?;
        reply_rx.recv().map_err(|_| "remote desktop session closed".to_string())?
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn portal_thread(
    store: TokenStore,
    token: Option<String>,
    setup_tx: mpsc::Sender<Result<Streams, String>>,
    rx: mpsc::Receiver<Req>,
) {
    futures_lite::future::block_on(async move {
        let had_token = token.is_some();
        let started = setup(token.as_deref()).await;
        let (rd, session, streams, new_token) = match started {
            Ok(s) => s,
            Err(SetupError { msg, drop_token }) => {
                if had_token && drop_token {
                    let _ = store.save(None);
                }
                let _ = setup_tx.send(Err(msg));
                return;
            }
        };
        let _ = store.save(new_token.as_deref());
        if setup_tx.send(Ok(streams)).is_err() {
            // The caller gave up waiting.
            let _ = session.close().await;
            return;
        }
        while let Ok(Req::Ops(ops, reply)) = rx.recv() {
            let _ = reply.send(run_ops(&rd, &session, &ops).await);
        }
        let _ = session.close().await;
    });
}

type Started = (
    ashpd::desktop::remote_desktop::RemoteDesktop,
    ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>,
    Streams,
    Option<String>,
);

/// Why setup failed, and whether the stored token is spent or refused.
#[derive(Debug, Clone, PartialEq)]
pub struct SetupError {
    pub msg: String,
    pub drop_token: bool,
}

impl From<String> for SetupError {
    /// After `Start`: the old token is used up (or the grant is unusable).
    fn from(msg: String) -> Self {
        SetupError { msg, drop_token: true }
    }
}

/// A portal call that failed before `Start`. A portal response (the user or
/// the portal said no) refuses the token; a D-Bus failure (the portal is not
/// up yet at login, a broken connection) never used it, so it is kept.
pub fn before_start(what: &str, refused: bool, e: impl std::fmt::Display) -> SetupError {
    SetupError { msg: format!("remote desktop portal: {what}: {e}"), drop_token: refused }
}

async fn setup(token: Option<&str>) -> Result<Started, SetupError> {
    use ashpd::desktop::PersistMode;
    use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
    use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};

    let err = |what: &str| {
        let what = what.to_string();
        move |e: ashpd::Error| before_start(&what, matches!(e, ashpd::Error::Response(_)), e)
    };
    let rd = RemoteDesktop::new().await.map_err(err("connect"))?;
    let sc = Screencast::new().await.map_err(err("screencast interface"))?;
    let session = rd.create_session(Default::default()).await.map_err(err("CreateSession"))?;
    rd.select_devices(
        &session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token),
    )
    .await
    .map_err(err("SelectDevices"))?
    .response()
    .map_err(err("SelectDevices"))?;
    sc.select_sources(&session, SelectSourcesOptions::default().set_sources(ashpd::enumflags2::BitFlags::from_flag(SourceType::Monitor)).set_multiple(true))
        .await
        .map_err(err("SelectSources"))?
        .response()
        .map_err(err("SelectSources"))?;
    let selected = rd
        .start(&session, None, Default::default())
        .await
        .map_err(|e| SetupError::from(format!("remote desktop portal: Start: {e}")))?
        .response()
        .map_err(|e| match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
                "drive input was not approved (the remote desktop dialog was cancelled)".to_string()
            }
            e => format!("remote desktop portal: Start: {e}"),
        })
        .map_err(SetupError::from)?;
    let devices = selected.devices();
    if !devices.contains(DeviceType::Keyboard) || !devices.contains(DeviceType::Pointer) {
        let _ = session.close().await;
        return Err(SetupError::from("drive input needs both keyboard and pointer access".to_string()));
    }
    let mut streams: Streams = selected
        .streams()
        .iter()
        .filter_map(|s| {
            let (x, y) = s.position()?;
            let (w, h) = s.size()?;
            (w > 0 && h > 0).then_some((s.pipe_wire_node_id(), [x as f64, y as f64, w as f64, h as f64]))
        })
        .collect();
    if streams.is_empty() {
        let _ = session.close().await;
        return Err(SetupError::from(
            "drive input needs the screens shared too (no monitor stream in the remote desktop session)".to_string(),
        ));
    }
    streams.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]).then(a.1[1].total_cmp(&b.1[1])));
    Ok((rd, session, streams, selected.restore_token().map(str::to_owned)))
}

async fn run_ops(
    rd: &ashpd::desktop::remote_desktop::RemoteDesktop,
    session: &ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>,
    ops: &[Op],
) -> Result<(), String> {
    use ashpd::desktop::remote_desktop::{Axis, KeyState};
    let state = |p: bool| if p { KeyState::Pressed } else { KeyState::Released };
    let mut held_keys: Vec<u32> = Vec::new();
    let mut held_buttons: Vec<u32> = Vec::new();
    for op in ops {
        let r = match *op {
            Op::Motion { stream, x, y } => rd.notify_pointer_motion_absolute(session, stream, x, y, Default::default()).await,
            Op::Button { code, pressed } => {
                track(&mut held_buttons, code, pressed);
                rd.notify_pointer_button(session, code as i32, state(pressed), Default::default()).await
            }
            Op::Axis { axis, steps } => {
                let axis = if axis == AXIS_VERTICAL { Axis::Vertical } else { Axis::Horizontal };
                rd.notify_pointer_axis_discrete(session, axis, steps, Default::default()).await
            }
            Op::Keysym { sym, pressed } => {
                track(&mut held_keys, sym, pressed);
                rd.notify_keyboard_keysym(session, sym as i32, state(pressed), Default::default()).await
            }
            Op::Sleep { ms } => {
                std::thread::sleep(Duration::from_millis(ms));
                Ok(())
            }
        };
        if let Err(e) = r {
            // Don't leave keys or buttons this batch pressed behind.
            for sym in held_keys.iter().rev() {
                let _ = rd.notify_keyboard_keysym(session, *sym as i32, KeyState::Released, Default::default()).await;
            }
            for code in held_buttons.iter().rev() {
                let _ = rd.notify_pointer_button(session, *code as i32, KeyState::Released, Default::default()).await;
            }
            return Err(format!("remote desktop portal: {e}"));
        }
    }
    Ok(())
}

fn track(held: &mut Vec<u32>, code: u32, pressed: bool) {
    if pressed {
        held.push(code);
    } else if let Some(i) = held.iter().rposition(|c| *c == code) {
        held.remove(i);
    }
}
