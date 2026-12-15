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
pub mod ax;
pub mod capture;
pub mod config;
pub mod device;
pub mod image;
pub mod input;
pub mod keys;
pub mod launch;
pub mod safety;
pub mod scrcpy;
pub mod supervisor;
pub mod testing;
pub mod uitree;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use freefall_client_core::backend::Backends;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{Args, RealSetup};
use freefall_client_core::session::Launcher;

use crate::ax::AndroidAx;
use crate::capture::AndroidCapture;
use crate::config::{AndroidConfig, DeviceConfig};
use crate::device::{BootProbe, Device};
use crate::input::AndroidInput;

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

/// Background UI-tree workers, one per device serial, kept alive for the
/// process lifetime (replaced if a device session is rebuilt after a reboot).
fn tree_workers() -> &'static Mutex<HashMap<String, uitree::TreeWorker>> {
    static WORKERS: OnceLock<Mutex<HashMap<String, uitree::TreeWorker>>> = OnceLock::new();
    WORKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn keep_tree_worker(dev: &Arc<Device>) {
    let mut workers = tree_workers().lock().unwrap_or_else(|e| e.into_inner());
    workers.insert(dev.adb.serial().to_string(), uitree::spawn_worker(dev.clone()));
}

/// The real per-device setup: capture (A), input/open/safety (B), UI tree (C)
/// and the boot-id process probe bound to this device's stand-in binding.
pub fn device_setup(dev: &Arc<Device>, _android: &AndroidConfig) -> Result<RealSetup, String> {
    keep_tree_worker(dev);
    let backends = Backends {
        capture: Box::new(AndroidCapture::new(dev.clone())),
        ax: Box::new(AndroidAx::new(dev.clone())),
        input: Box::new(AndroidInput::new(dev.clone())),
        probe: Box::new(BootProbe(dev.clone())),
    };
    Ok(setup_from(dev, backends, launch::open_app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Policy;
    use crate::device::stand_in_binding;
    use crate::testing::FakeAdb;

    #[test]
    fn device_setup_wires_capture_input_ax_and_boot_probe() {
        let serial = format!("setup-test-{}", std::process::id());
        let fake = Arc::new(FakeAdb::new());
        fake.on("boot_id", "boot-1\n");
        let cfg = DeviceConfig {
            serial: serial.clone(),
            screen: "phone".into(),
            mode: Mode::Drive,
            policy: Policy::Playground,
            ..Default::default()
        };
        let binding = stand_in_binding(&serial, "boot-1");
        let dev = Arc::new(Device::new("oppo", cfg, fake.adb(&serial), binding, "boot-1".into()));
        let setup = device_setup(&dev, &AndroidConfig::default()).unwrap();
        assert_eq!(setup.binding, Some(binding));
        assert_eq!(setup.screen_names, vec![(1, "phone".to_string())]);
        assert!(setup.launcher.is_some());
        assert_eq!(setup.backends.input.name(), "scrcpy");
        assert_eq!(setup.backends.probe.start_time(binding.pid), Some(binding.start_time));
    }
}
