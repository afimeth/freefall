//! Freefall client for Linux.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Linux backends:
//!
//! - X11: full screen from the root window; Private mode composites only the
//!   bound process's top-level windows (XComposite, `_NET_WM_PID` plus the
//!   /proc start time). Drive-mode input with XTest.
//! - Wayland: the xdg-desktop-portal ScreenCast picker. Full screen is a
//!   monitor source; Private mode a window source, so the compositor sends
//!   that one window only. Drive-mode input through the RemoteDesktop portal,
//!   which asks the user first.
//! - Accessibility on both: AT-SPI over D-Bus, the target's application only
//!   ([`atspi`]). Background mode acts through AT-SPI actions (Action,
//!   EditableText, Component.GrabFocus), never the pointer.
//!
//! KDE Plasma Wayland is wired ([`real_setup`]): capture through the
//! ScreenCast portal and PipeWire ([`capture`]), accessibility and Background
//! mode through AT-SPI ([`atspi`]), drive mode through the RemoteDesktop
//! portal or, when chosen with `--input-backend uinput`, `/dev/uinput`
//! ([`input`]). X11 is not built yet and fails with a clear error.

pub mod atspi;
#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
pub mod input;
pub mod display;
pub mod proc;

use freefall_client_core::backend::Backends;
#[cfg(target_os = "linux")]
use freefall_client_core::{plan::PlannedEvent, privacy::TargetBinding, protocol::Mode, runner};

pub const CLIENT_NAME: &str = "freefall-linux/0.1";

/// The target's window rectangles for AT-SPI, from capture's KWin list.
#[cfg(target_os = "linux")]
struct KwinGeometry;
#[cfg(target_os = "linux")]
impl atspi::WindowGeometry for KwinGeometry {
    fn target_windows(&self, t: TargetBinding) -> Vec<[f64; 4]> {
        capture::kwin::target_window_rects(t)
    }
}

/// Background-mode input through AT-SPI actions.
#[cfg(target_os = "linux")]
struct AtspiBg(atspi::AtspiBackground);
#[cfg(target_os = "linux")]
impl input::BackgroundPoster for AtspiBg {
    fn post(&mut self, e: &[PlannedEvent], t: TargetBinding) -> Result<&'static str, String> {
        self.0.post_events(e, t)
    }
}

/// Drive mode's front check through AT-SPI.
#[cfg(target_os = "linux")]
struct AtspiFrontCheck(atspi::AtspiFront);
#[cfg(target_os = "linux")]
impl input::FrontCheck for AtspiFrontCheck {
    fn is_front(&self, t: TargetBinding) -> Result<bool, String> {
        self.0.is_active(t)
    }
}

/// `open "App"`: bring a running app's window forward through KWin, else
/// launch it from its desktop file.
#[cfg(target_os = "linux")]
pub fn open_or_activate(name: &str) -> Result<&'static str, String> {
    if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("kde")))
        && capture::kwin::activate_app(name).unwrap_or(false)
    {
        return Ok("noop");
    }
    input::launch::open_app(name)
}

/// Which drive backend `--input-backend` picks (portal unless "uinput").
#[cfg(target_os = "linux")]
pub fn drive_backend(mode: Mode, flag: Option<&str>) -> Result<Option<input::DriveBackend>, String> {
    match flag {
        None | Some("portal") => Ok((mode == Mode::Drive).then_some(input::DriveBackend::Portal)),
        Some("uinput") => Ok((mode == Mode::Drive).then_some(input::DriveBackend::Uinput)),
        Some(other) => Err(format!("--input-backend {other}: use portal or uinput")),
    }
}

/// The real Linux setup (KDE Plasma Wayland). Portal dialogs show only with
/// `--interactive-approval`; otherwise stored restore tokens must exist.
#[cfg(target_os = "linux")]
pub fn real_setup(args: &runner::Args) -> Result<runner::RealSetup, String> {
    use runner::RealSetup;
    match display::detect(&|k| std::env::var(k).ok()) {
        display::DisplayServer::Wayland => {}
        display::DisplayServer::X11 => return Err(capture::x11::NOT_BUILT.to_string()),
        display::DisplayServer::None => return Err("no graphical session (neither WAYLAND_DISPLAY nor DISPLAY is set)".into()),
    }
    let drive = drive_backend(args.mode, args.input_backend.as_deref())?;
    let binding = args.private.as_deref().map(capture::find_target).transpose()?;
    let token_dir = capture::tokens::default_dir();
    let cap = capture::open(capture::PortalCaptureConfig {
        private: binding.zip(args.private.clone()).map(|(b, a)| capture::PrivateTarget { binding: b, app: a }),
        token_dir: token_dir.clone(),
        max_edge: 1568,
        jpeg_quality: 80,
        interactive: args.interactive_approval,
    })?;
    let ax = atspi::connect(Box::new(KwinGeometry), Box::new(proc::ProcProbe))?;
    let input = input::LinuxInput::new(
        input::LinuxInputConfig { mode: args.mode, drive, token_dir, interactive: args.interactive_approval },
        Some(Box::new(AtspiBg(ax.background()))),
    )?
    .with_front_check(Box::new(AtspiFrontCheck(ax.front())));
    Ok(RealSetup {
        screen_names: cap.screen_names(),
        launcher: Some(open_or_activate),
        binding,
        backends: Backends { capture: Box::new(cap), ax: Box::new(ax), input: Box::new(input), probe: Box::new(proc::ProcProbe) },
    })
}

/// The backends alone, for the older `runner::main` entry.
#[cfg(target_os = "linux")]
pub fn real_backends() -> Result<Backends, String> {
    real_setup(&runner::Args::default()).map(|s| s.backends)
}

/// Off Linux there are no real backends.
#[cfg(not(target_os = "linux"))]
pub fn real_backends() -> Result<Backends, String> {
    Err("freefall-linux runs on Linux only".into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use input::DriveBackend;

    #[test]
    fn input_backend_flag() {
        assert_eq!(drive_backend(Mode::Drive, None), Ok(Some(DriveBackend::Portal)));
        assert_eq!(drive_backend(Mode::Drive, Some("portal")), Ok(Some(DriveBackend::Portal)));
        assert_eq!(drive_backend(Mode::Drive, Some("uinput")), Ok(Some(DriveBackend::Uinput)));
        assert_eq!(drive_backend(Mode::Background, Some("uinput")), Ok(None));
        assert_eq!(drive_backend(Mode::DryRun, None), Ok(None));
        assert!(drive_backend(Mode::Drive, Some("xtest")).is_err());
    }
}
