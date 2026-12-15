//! Linux input: drive mode posts system input through the RemoteDesktop
//! portal (KWin shows its consent dialog and an "is being controlled"
//! indicator), or through `/dev/uinput` when that fallback is chosen
//! explicitly. Background mode never posts system input: it hands the events
//! to a [`BackgroundPoster`] (AT-SPI actions on the bound target).
//!
//! Also here: the `open "App"` launcher ([`launch`]) and the optional stop
//! chord ([`escape`]).
//!
//! This module never imports the capture or atspi modules; the integrator
//! connects them through [`BackgroundPoster`].

pub mod escape;
pub mod keymap;
pub mod launch;
pub mod portal_rd;
mod tokens;
pub mod uinput;

use std::path::PathBuf;

use freefall_client_core::backend::Input;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

/// Background-mode delivery to the bound target without the pointer
/// (implemented by atspi's background poster, wired in lib.rs).
pub trait BackgroundPoster {
    /// Returns `observed.via` (`ax-press`, `ax-insert`, ...).
    fn post(&mut self, events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String>;
}

/// Is the bound target's window the active one? Drive input lands on
/// whatever window is under the pointer or holds keyboard focus, while a
/// Private-mode frame shows the target's window even when another app covers
/// it. With a target bound, drive input is refused unless the target is in
/// front (implemented through AT-SPI's STATE_ACTIVE, wired in lib.rs).
pub trait FrontCheck {
    fn is_front(&self, target: TargetBinding) -> Result<bool, String>;
}

/// The error a drive command gets while another window is in front.
pub const NOT_IN_FRONT: &str =
    "off_target_window: the target app is not the active window (another window would get this input); write open \"App\" to bring it forward";

/// Which system-input backend drive mode uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveBackend {
    /// RemoteDesktop portal (default).
    Portal,
    /// `/dev/uinput`, only when chosen explicitly (`--input-backend uinput`).
    Uinput,
}

impl DriveBackend {
    pub fn name(self) -> &'static str {
        match self {
            DriveBackend::Portal => "portal-remote-desktop",
            DriveBackend::Uinput => "uinput",
        }
    }
}

pub struct LinuxInputConfig {
    /// The session mode. Fixed for the life of the backend.
    pub mode: Mode,
    /// The drive backend; `None` means `Portal` in drive mode, unused otherwise.
    pub drive: Option<DriveBackend>,
    /// Where restore tokens live (`$XDG_STATE_HOME/freefall`).
    pub token_dir: PathBuf,
    /// May a portal consent dialog show? Off for unattended fleet clients:
    /// then a missing or rejected token is an error, not a dialog that waits.
    pub interactive: bool,
}

/// The seam between `LinuxInput` and a system-input backend (the portal
/// session, uinput, or a test mock). Implementations validate the whole batch
/// before posting any of it.
pub trait DriveSink {
    fn send(&mut self, events: &[PlannedEvent]) -> Result<(), String>;
}

/// `$XDG_STATE_HOME/freefall`, or `~/.local/state/freefall`.
pub fn default_token_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d).join("freefall"));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/state/freefall"))
}

/// The stream whose logical rectangle `[x, y, w, h]` contains `point` (global
/// logical coordinates), and the point local to that stream. Rectangles are
/// half-open: the right and bottom edges belong to the next output.
pub fn locate(point: (f64, f64), streams: &[(u32, [f64; 4])]) -> Option<(u32, f64, f64)> {
    let (x, y) = point;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    streams.iter().find_map(|&(id, [sx, sy, w, h])| {
        (x >= sx && x < sx + w && y >= sy && y < sy + h).then_some((id, x - sx, y - sy))
    })
}

pub struct LinuxInput {
    mode: Mode,
    drive_name: &'static str,
    drive: Option<Box<dyn DriveSink>>,
    background: Option<Box<dyn BackgroundPoster>>,
    front: Option<Box<dyn FrontCheck>>,
}

impl LinuxInput {
    /// In drive mode this opens the system-input backend now (the portal
    /// session asks for consent here, before any task runs).
    pub fn new(cfg: LinuxInputConfig, background: Option<Box<dyn BackgroundPoster>>) -> Result<Self, String> {
        let backend = cfg.drive.unwrap_or(DriveBackend::Portal);
        let drive: Option<Box<dyn DriveSink>> = match cfg.mode {
            Mode::Drive => Some(match backend {
                DriveBackend::Portal => Box::new(portal_rd::PortalSession::start(&cfg.token_dir, cfg.interactive)?),
                DriveBackend::Uinput => Box::new(uinput::UinputSink::open_for_displays()?),
            }),
            _ => None,
        };
        Ok(LinuxInput { mode: cfg.mode, drive_name: backend.name(), drive, background, front: None })
    }

    /// Build with a given drive sink (tests, or a sink the caller opened).
    pub fn with_sink(
        mode: Mode,
        backend: DriveBackend,
        drive: Option<Box<dyn DriveSink>>,
        background: Option<Box<dyn BackgroundPoster>>,
    ) -> Self {
        LinuxInput { mode, drive_name: backend.name(), drive, background, front: None }
    }

    /// Refuse drive input for a bound target that is not in front.
    pub fn with_front_check(mut self, front: Box<dyn FrontCheck>) -> Self {
        self.front = Some(front);
        self
    }
}

impl Input for LinuxInput {
    fn name(&self) -> &'static str {
        match self.mode {
            Mode::Background => "at-spi-actions",
            _ => self.drive_name,
        }
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String> {
        if mode != self.mode {
            return Err(format!("bad_command: mode {} in a {} session", mode.as_str(), self.mode.as_str()));
        }
        match mode {
            Mode::DryRun => Err("bad_command: dry-run must never reach an input backend".into()),
            Mode::Background => {
                let target = target.ok_or("no_target_app")?;
                let poster = self.background.as_mut().ok_or("bad_command: background mode needs AT-SPI")?;
                poster.post(events, target)
            }
            Mode::Drive => {
                if let (Some(t), Some(front)) = (target, self.front.as_ref())
                    && !front.is_front(t)?
                {
                    return Err(NOT_IN_FRONT.into());
                }
                let sink = self.drive.as_mut().ok_or("bad_command: drive input is not open")?;
                sink.send(events)?;
                Ok("hid-events")
            }
        }
    }
}
