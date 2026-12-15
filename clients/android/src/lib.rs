//! Freefall client for Android devices over adb: one process on msi joins the
//! fleet once per Android device.
//!
//! This crate owns the shared contract (`device.rs`, `adb.rs`, `testing.rs`),
//! the config parser, the per-device supervisor and the command line entry.
//! The capture, input and UI-tree backends live in their own modules and are
//! wired into [`device_setup`] once they land.

// These workspace-pinned dependencies belong to the Android backends
// (`jpeg-encoder` for frames, `png` for screencap, `roxmltree` for
// uiautomator XML). They are listed here now so package A/B/C branch from the
// same manifest; the backend modules use them when wired.
use jpeg_encoder as _;
use png as _;
use roxmltree as _;

pub mod adb;
pub mod config;
pub mod device;
pub mod supervisor;
pub mod testing;

use std::path::PathBuf;
use std::sync::Arc;

use freefall_client_core::backend::Backends;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{Args, RealSetup};
use freefall_client_core::session::Launcher;

use crate::config::{AndroidConfig, DeviceConfig};
use crate::device::Device;

pub const CLIENT_NAME: &str = "freefall-android/0.1";

/// The fleet `Args` for one device. Every device is its own machine, has its
/// own token file, takes requests=false (stdin cannot be shared), and binds
/// the session to the stand-in app `android-NAME`.
pub fn device_args(android: &AndroidConfig, name: &str, cfg: &DeviceConfig) -> Args {
    let mut args = Args::default();
    args.brain = android.brain.clone();
    args.mode = cfg.mode;
    args.private = Some(format!("android-{name}"));
    args.fleet = true;
    args.machine = Some(name.to_string());
    args.token_file = Some(PathBuf::from(&cfg.token_file));
    args.requests = false;
    args.drive_consent = cfg.mode == Mode::Drive;
    args.display = 1;
    args
}

/// Build the core `RealSetup` around a device's stand-in binding, roster
/// screen name and supplied backends. This is the part of `device_setup` that
/// does not depend on which capture/input/UI-tree implementations are used.
pub fn setup_from(dev: &Arc<Device>, backends: Backends, launcher: Launcher) -> RealSetup {
    RealSetup {
        backends,
        binding: Some(dev.binding),
        screen_names: vec![(1, dev.cfg.screen.clone())],
        launcher: Some(launcher),
    }
}

/// Build the real setup with a supplied backend factory (tests and the final
/// wiring use this helper).
pub fn device_setup_with<F>(
    dev: &Arc<Device>,
    launcher: Launcher,
    make: F,
) -> Result<RealSetup, String>
where
    F: FnOnce(&Arc<Device>) -> Result<Backends, String>,
{
    let backends = make(dev)?;
    Ok(setup_from(dev, backends, launcher))
}

/// The real per-device setup.
///
/// Final wiring of packages A (capture), B (input/launch) and C (UI tree) into
/// this function happens after those modules land; until then the binary
/// reports this clearly instead of pretending to capture or inject input.
pub fn device_setup(dev: &Arc<Device>, _android: &AndroidConfig) -> Result<RealSetup, String> {
    Err(format!(
        "device {}: Android backends (capture/input/ui tree) are not wired yet",
        dev.name
    ))
}
