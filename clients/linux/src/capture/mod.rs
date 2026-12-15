//! Screen capture on KDE Plasma (Wayland): the xdg-desktop-portal ScreenCast
//! portal plus PipeWire, and KWin's D-Bus window info for Private mode.
//!
//! - Full screen: a MONITOR source with `multiple = true`, one PipeWire
//!   stream per output. Display ids 1..n follow stream position (x, then y);
//!   logical rects come from the stream position and size, scale = buffer
//!   px / logical px.
//! - Private mode: a WINDOW source. The user picks the target's window once
//!   in KDE's dialog; a restore token is used after that. The picked stream
//!   must match one of the target's KWin windows by size (±2 px) or the
//!   capture fails closed and the token is dropped. Every grab re-checks the
//!   window's uuid, pid and process start time; on any mismatch the frame
//!   carries `owner = None` and the core `FrameGuard` stops capture.
//!
//! **Known limitation:** a window stream shows exactly one toplevel window.
//! Separate dialog windows of the target (a Save dialog, a popup that is its
//! own toplevel) are not in the frame. An opt-in `--private-mask` (monitor
//! stream masked to the target's windows, minus windows stacked above them)
//! is a planned follow-up, not built here.
//!
//! X11 capture is a stub ([`x11`]) that returns an error.

pub mod encode;
pub mod kwin;
pub mod layout;
pub mod portal;
pub mod stream;
pub mod tokens;
pub mod x11;

use std::path::PathBuf;
use std::time::Duration;

use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;

use crate::proc::ProcProbe;
use encode::RawFrame;
use layout::{KOutput, MonitorGeom};
use portal::{PortalSession, Source, StartError};
use stream::StreamThread;
use tokens::TokenStore;

pub const DEFAULT_MAX_EDGE: u32 = 1568;
pub const DEFAULT_JPEG_QUALITY: u8 = 80;
/// The first grab after open waits this long for a first buffer.
pub const FIRST_FRAME_WAIT: Duration = Duration::from_secs(1);
/// A frame older than this from a stream that ended is `capture_stale`.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// The Private-mode target: the bound app instance and the name it was found by.
#[derive(Debug, Clone)]
pub struct PrivateTarget {
    pub binding: TargetBinding,
    pub app: String,
}

#[derive(Debug, Clone)]
pub struct PortalCaptureConfig {
    /// Some = Private mode (window source), None = full screen (monitors).
    pub private: Option<PrivateTarget>,
    /// Where restore tokens live (`tokens::default_dir()`).
    pub token_dir: PathBuf,
    pub max_edge: u32,
    pub jpeg_quality: u8,
    /// Let KDE's picker dialog show. Off for unattended fleet clients: then a
    /// missing or rejected token is an error, never a dialog that waits.
    pub interactive: bool,
}

impl PortalCaptureConfig {
    pub fn new(private: Option<PrivateTarget>) -> Self {
        PortalCaptureConfig {
            private,
            token_dir: tokens::default_dir(),
            max_edge: DEFAULT_MAX_EDGE,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            interactive: false,
        }
    }
}

struct Monitor {
    slot: usize,
    info: DisplayInfo,
}

struct PrivateState {
    binding: TargetBinding,
    /// The KWin window the stream shows.
    uuid: String,
    /// Its last known frame rect (global logical).
    rect: [f64; 4],
}

/// What `open` learned, for probes and logs.
#[derive(Debug, Clone)]
pub struct OpenReport {
    pub source: &'static str,
    /// A stored token was sent with SelectSources.
    pub used_token: bool,
    /// How long the portal's Start took (a restore answers at once; a picker
    /// waits for the user).
    pub start_took: Duration,
    pub streams: Vec<portal::PortalStream>,
    pub token_file: PathBuf,
    /// Negotiated PipeWire buffer size per stream.
    pub buffer_sizes: Vec<Option<(u32, u32)>>,
}

pub struct PortalCapture {
    // Field order is drop order: PipeWire first, then the portal session.
    pw: StreamThread,
    _session: PortalSession,
    monitors: Vec<Monitor>,
    private: Option<PrivateState>,
    displays: Vec<DisplayInfo>,
    max_edge: u32,
    quality: u8,
    report: OpenReport,
}

fn machine() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "this machine".into())
}

fn kscreen_outputs() -> Vec<KOutput> {
    std::process::Command::new("kscreen-doctor")
        .arg("-j")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| layout::parse_kscreen(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// Resolve an app name to one running instance: KWin window match, then its
/// pid, then the pid's /proc start time. Exactly one pid must match.
pub fn find_target(app: &str) -> Result<TargetBinding, String> {
    let windows = kwin::windows_matching(app)?;
    let pid = kwin::pick_target_pid(&windows, app)?;
    let start_time = ProcProbe.start_time(pid).ok_or_else(|| format!("\"{app}\" (pid {pid}) exited"))?;
    let binding = TargetBinding { pid, start_time };
    kwin::remember_target(binding, app);
    Ok(binding)
}

/// Start the portal session and its PipeWire stream(s).
pub fn open(cfg: PortalCaptureConfig) -> Result<PortalCapture, String> {
    let mut store = TokenStore::load(&cfg.token_dir)?;
    let (source, key, private_windows) = match &cfg.private {
        None => (Source::Monitors, "monitor".to_string(), Vec::new()),
        Some(t) => {
            kwin::remember_target(t.binding, &t.app);
            let wins = kwin::target_windows(t.binding, true);
            let first = wins.first().ok_or_else(|| format!("Private mode: \"{}\" has no capturable window on this desktop", t.app))?;
            (Source::Window, format!("window:{}", first.app_id()), wins)
        }
    };
    let token = store.take(&key)?;
    if token.is_none() && !cfg.interactive {
        return Err(format!(
            "capture needs a one-time approval on {}: run once with interactive approval to pick the {}",
            machine(),
            if source == Source::Monitors { "screens" } else { "window" }
        ));
    }
    let used_token = token.is_some();
    let started =
        portal::start(source, token.clone(), cfg.interactive).map_err(|e| settle_token(&mut store, &key, token, source, e))?;
    // A monitor approval is kept whatever fails next (the old token is used
    // up now); a window approval only once the pick is checked below.
    if source == Source::Monitors
        && let Some(tok) = &started.restore_token
    {
        store.put(&key, tok)?;
    }

    let nodes: Vec<u32> = started.streams.iter().map(|s| s.node_id).collect();
    let pw = stream::spawn(started.fd, nodes)?;
    let outputs = kscreen_outputs();

    let mut private = None;
    if let Some(t) = &cfg.private {
        // KDE's window streams carry no portal `size`; the negotiated buffer
        // size divided by a candidate scale gives the logical size.
        let candidates: Vec<(i32, i32)> = match started.streams[0].size {
            Some(sz) => vec![sz],
            None => {
                let (bw, bh) = pw.slots[0]
                    .size(Duration::from_secs(2))
                    .ok_or("Private mode: the window stream sent no format")?;
                let mut scales = vec![1.0];
                scales.extend(outputs.iter().map(|o| o.scale));
                layout::logical_candidates((bw, bh), &scales)
            }
        };
        let sizes: Vec<[f64; 2]> = private_windows.iter().map(|w| [w.rect[2], w.rect[3]]).collect();
        let Some(i) = candidates.iter().find_map(|c| layout::match_stream_window(*c, &sizes)) else {
            // Fail closed: the user picked another app's window. The token
            // stays cleared; the stream and session close on return.
            return Err(format!(
                "Private mode: the picked window ({:?}) is not a window of \"{}\"; pick the target's window",
                candidates.first(),
                t.app
            ));
        };
        let w = &private_windows[i];
        private = Some(PrivateState { binding: t.binding, uuid: w.uuid.clone(), rect: w.rect });
    }
    if source == Source::Window
        && let Some(tok) = &started.restore_token
    {
        store.put(&key, tok)?;
    }

    let (monitors, displays) = if private.is_some() {
        let mut d = layout::displays_from_outputs(&outputs);
        if d.is_empty() {
            let r = private.as_ref().map(|p| p.rect).unwrap_or([0.0, 0.0, 1.0, 1.0]);
            d.push(DisplayInfo { id: 1, width_pt: r[2], height_pt: r[3], scale: 1.0, origin: [r[0], r[1]] });
        }
        (Vec::new(), d)
    } else {
        let geoms: Vec<MonitorGeom> = started
            .streams
            .iter()
            .zip(&pw.slots)
            .map(|(s, slot)| MonitorGeom {
                position: s.position.unwrap_or((0, 0)),
                size: s.size.unwrap_or((0, 0)),
                buffer_width: slot.size(Duration::from_secs(2)).map(|(w, _)| w),
            })
            .collect();
        let mut geoms = geoms;
        for (g, slot) in geoms.iter_mut().zip(&pw.slots) {
            // No logical size from the portal: fall back to the buffer size.
            if g.size.0 <= 0 || g.size.1 <= 0 {
                let (w, h) = slot.size(Duration::ZERO).ok_or("capture: a monitor stream has no size")?;
                g.size = (w as i32, h as i32);
            }
        }
        let laid = layout::layout(&geoms);
        let displays = laid.iter().map(|(_, d)| d.clone()).collect();
        (laid.into_iter().map(|(slot, info)| Monitor { slot, info }).collect(), displays)
    };

    let report = OpenReport {
        source: if source == Source::Monitors { "monitor" } else { "window" },
        used_token,
        start_took: started.start_took,
        streams: started.streams.clone(),
        token_file: store.path().to_path_buf(),
        buffer_sizes: pw.slots.iter().map(|s| s.size(Duration::ZERO)).collect(),
    };
    Ok(PortalCapture {
        pw,
        _session: started.session,
        monitors,
        private,
        displays,
        max_edge: cfg.max_edge,
        quality: cfg.jpeg_quality,
        report,
    })
}

/// The token store after a failed `portal::start`, and the error message.
/// The old token was taken out of the store before the call:
/// - rejected (cancelled, refused, not accepted): it stays gone;
/// - failed before `Start` (portal not up yet, a D-Bus error): it was never
///   used, so it goes back, and an unattended client can try again later;
/// - failed after `Start`: the old one is used up; the new one is kept for a
///   monitor source. A window token is only kept once the picked window has
///   been checked against the target, which did not happen here.
pub fn settle_token(store: &mut TokenStore, key: &str, old: Option<String>, source: Source, e: StartError) -> String {
    match e {
        StartError::Rejected(msg) => msg,
        StartError::Failed(msg) => {
            if let Some(t) = old {
                let _ = store.put(key, &t);
            }
            msg
        }
        StartError::FailedAfterStart { msg, new_token } => {
            if let (Some(t), Source::Monitors) = (new_token, source) {
                let _ = store.put(key, &t);
            }
            msg
        }
    }
}

fn black_frame() -> Result<Frame, String> {
    let rgb = vec![0u8; 16 * 16 * 3];
    Ok(Frame { jpeg: encode::rgb_to_jpeg(&rgb, 16, 16, 50)?, width: 16, height: 16, owner: None })
}

impl PortalCapture {
    /// Output name per display id, from `kscreen-doctor -j` matched by
    /// position, else `screen-<id>`.
    pub fn screen_names(&self) -> Vec<(u32, String)> {
        layout::names_by_position(&self.displays, &kscreen_outputs())
    }

    pub fn report(&self) -> &OpenReport {
        &self.report
    }

    /// The window the Private stream shows, if KWin still knows it and it is
    /// still the bound process's.
    fn private_window(&self) -> Option<kwin::KwinWindow> {
        let p = self.private.as_ref()?;
        let w = kwin::window(&p.uuid).ok().flatten()?;
        kwin::owner_check(Some(&w), p.binding, &|pid| ProcProbe.start_time(pid))?;
        Some(w)
    }

    fn latest(&self, slot: usize) -> Result<RawFrame, String> {
        self.pw.slots.get(slot).ok_or("capture: no such stream")?.latest(FIRST_FRAME_WAIT, STALE_AFTER)
    }
}

impl Capture for PortalCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.clone()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.displays.iter().find(|d| d.id == display).map(|d| [d.origin[0], d.origin[1], d.width_pt, d.height_pt])
    }

    /// Private mode: the one target window the stream shows, when it is on
    /// screen and capturable. Full screen: nothing (other apps' windows are
    /// never listed).
    fn windows(&self) -> Vec<WindowInfo> {
        let Some(p) = &self.private else { return Vec::new() };
        let desk = kwin::current_desktop();
        match self.private_window() {
            Some(w) if !w.minimized && !w.exclude_from_capture && w.on_desktop(desk.as_deref()) => {
                vec![WindowInfo { owner: p.binding, rect: w.rect, on_screen: true }]
            }
            _ => Vec::new(),
        }
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        if let Some(p) = &self.private {
            let binding = p.binding;
            let Some(w) = self.private_window() else {
                // Window gone, or pid / start time changed: no pixels, and
                // owner None trips the core FrameGuard for good.
                return black_frame();
            };
            if w.exclude_from_capture {
                return black_frame();
            }
            if let Some(p) = self.private.as_mut() {
                p.rect = w.rect;
            }
            let raw = self.latest(0)?;
            let canvas = encode::compose_region(&raw, w.rect, plan.region)?;
            let (jpeg, width, height) = encode::to_jpeg(&canvas, self.max_edge, self.quality)?;
            return Ok(Frame { jpeg, width, height, owner: Some(binding) });
        }
        let m = self.monitors.iter().find(|m| m.info.id == display).ok_or_else(|| format!("capture: no display {display}"))?;
        let raw = self.latest(m.slot)?;
        let (jpeg, width, height) = encode::to_jpeg(&raw, self.max_edge, self.quality)?;
        Ok(Frame { jpeg, width, height, owner: None })
    }
}
