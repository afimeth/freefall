//! Per-device thread loop: wait for adb, build a fresh device/setup, run the
//! fleet client, and decide whether to restart after a session ends.
//!
//! - An ended capture (`capture_ended: ...`, including a rebooted device whose
//!   boot id changed) stops the server for that device and starts the loop
//!   again with a fresh stand-in binding.
//! - An adb failure outside the fleet loop (`adb_offline`, `capture_stale`)
//!   also runs the shutdown hook and restarts the device after `RETRY_S`.
//! - A rejected token (`AUTH_REJECTED`) stops that device for good.
//! - A config/policy refusal (drive mode without `allow_headless_drive`, a bad
//!   token file) stops that device for good with `StopReason::Config`; other
//!   permanent errors stop it with `StopReason::Fatal`. Other devices keep
//!   running.
//!
//! Short adb drops stay inside `run_fleet`: capture reports `capture_stale`,
//! the WebSocket reconnects with core's backoff, and the machine stays in the
//! roster. Only `gone_after_s` of offline time or a reboot ends the capture.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use freefall_client_core::fleet::is_fatal;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args};
use freefall_client_core::transport::AUTH_REJECTED;

use crate::adb::{ADB_OFFLINE, Adb, AdbState};
use crate::config::{AndroidConfig, DeviceConfig};
use crate::device::{Device, Shared, parse_wm_size, set_current, stand_in_binding};

/// Retry delay after a session ends (not after a short adb wait).
pub const RETRY_S: u64 = 5;
/// `wait_online` backoff: 2, 4, 8, 16, 32, 60 s, then every 60 s.
pub const WAIT_BACKOFF_S: [u64; 6] = [2, 4, 8, 16, 32, 60];
/// The optional reconnect_hook runs at most this often.
pub const HOOK_EVERY: Duration = Duration::from_secs(300);

/// One device to supervise: its name, config and the shared `[android]` config.
#[derive(Debug, Clone)]
pub struct Job {
    pub name: String,
    pub cfg: DeviceConfig,
    pub android: AndroidConfig,
}

/// Why a device thread ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// SIGTERM/SIGINT asked us to stop.
    Stopped,
    /// The brain rejected the device's token: no retry.
    AuthRejected,
    /// A config/policy refusal that a restart cannot fix; the process exits 2
    /// so systemd's RestartPreventExitStatus applies.
    Config(String),
    /// Any other error that a restart cannot fix.
    Fatal(String),
}

pub type RunHook = Box<dyn Fn(&Arc<Device>, &Args) -> Result<(), String> + Send + Sync>;
pub type ShutdownHook = Box<dyn Fn(&str) + Send + Sync>;
pub type SleepHook = Box<dyn Fn(Duration) + Send + Sync>;
pub type MakeAdbHook = Box<dyn Fn(&str, &AndroidConfig) -> Adb + Send + Sync>;

/// Hooks so tests can drive the supervisor without adb, a brain or sleeps.
pub struct Hooks {
    /// Run one fleet session: build the `RealSetup` and call `run_fleet`.
    pub run: RunHook,
    /// Stop the per-device transport (scrcpy server and its forwards).
    pub shutdown: ShutdownHook,
    /// Sleep for a duration (tests replace it with a no-op).
    pub sleep: SleepHook,
    /// Build the adb handle for a serial (tests use `FakeAdb`).
    pub make_adb: MakeAdbHook,
}

impl Hooks {
    pub fn new(
        run: impl Fn(&Arc<Device>, &Args) -> Result<(), String> + Send + Sync + 'static,
        shutdown: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        Hooks {
            run: Box::new(run),
            shutdown: Box::new(shutdown),
            sleep: Box::new(std::thread::sleep),
            make_adb: Box::new(|serial, android| Adb::new(&android.adb, serial)),
        }
    }

    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleep = Box::new(sleep);
        self
    }

    pub fn with_adb(
        mut self,
        make: impl Fn(&str, &AndroidConfig) -> Adb + Send + Sync + 'static,
    ) -> Self {
        self.make_adb = Box::new(make);
        self
    }
}

/// How one `run_fleet` result is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Restart,
    AuthRejected,
    Config,
    Fatal,
}

fn is_config_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("chmod 600")
        || lower.contains("must be private")
        || lower.contains("allow_headless_drive")
}

/// Classify a `run_fleet` error: a rejected token stops, `capture_ended` and
/// adb offline/stale errors restart with a fresh setup, config/policy errors
/// stop with `Config`, everything else is fatal for this device.
pub fn classify_error(err: &str) -> Outcome {
    if err.starts_with(AUTH_REJECTED) {
        Outcome::AuthRejected
    } else if is_fatal(err) || err.starts_with(ADB_OFFLINE) || err.starts_with("capture_stale") {
        Outcome::Restart
    } else if is_config_error(err) {
        Outcome::Config
    } else {
        Outcome::Fatal
    }
}

/// Wait between `wait_online` attempts.
pub fn wait_delay(attempt: u32) -> Duration {
    let idx = (attempt as usize).min(WAIT_BACKOFF_S.len() - 1);
    Duration::from_secs(WAIT_BACKOFF_S[idx])
}

/// A drive-mode device needs `[client] allow_headless_drive = true` in the
/// private `client.toml`, the same rule every headless fleet client follows.
pub fn drive_allowed(cfg: &DeviceConfig, client_toml: &std::path::Path) -> Result<(), String> {
    if cfg.mode == Mode::Drive {
        runner::headless_drive_allowed(client_toml)
    } else {
        Ok(())
    }
}

fn check_drive(cfg: &DeviceConfig) -> Result<(), String> {
    if cfg.mode != Mode::Drive {
        return Ok(());
    }
    let path = runner::config_path("client.toml")
        .ok_or_else(|| "drive mode needs a config directory for client.toml".to_string())?;
    drive_allowed(cfg, &path)
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool, sleep: &dyn Fn(Duration)) -> bool {
    let mut left = total;
    while !left.is_zero() {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let step = left.min(Duration::from_millis(100));
        sleep(step);
        left = left.saturating_sub(step);
    }
    !stop.load(Ordering::SeqCst)
}

fn is_tcp_serial(serial: &str) -> bool {
    serial.contains(':')
}

fn run_reconnect_hook(cmd: &str) {
    if cmd.trim().is_empty() {
        return;
    }
    eprintln!("android: running reconnect_hook (100s timeout)");
    // The hook is the operator's own command; `timeout` enforces the 100 s cap
    // without leaving a child behind.
    match std::process::Command::new("timeout")
        .args(["100", "sh", "-c", cmd])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("android: reconnect_hook exited with {status}"),
        Err(e) => eprintln!("android: reconnect_hook failed to start: {e}"),
    }
}

/// Poll `adb get-state` until the device is available. Returns false when the
/// stop flag is set first. For `host:port` serials this runs `adb connect`
/// on each attempt. `last_hook` is kept by the caller across calls so the
/// reconnect hook still runs at most once per `HOOK_EVERY` for one device.
pub fn wait_online(
    adb: &Adb,
    cfg: &DeviceConfig,
    stop: &AtomicBool,
    sleep: &dyn Fn(Duration),
    last_hook: &mut Option<Instant>,
) -> bool {
    let mut attempt = 0u32;
    let mut last_state: Option<AdbState> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if is_tcp_serial(&cfg.serial) {
            let _ = adb.connect();
        }
        let state = adb.state();
        if state == AdbState::Device {
            return true;
        }
        if last_state != Some(state) {
            let label = match state {
                AdbState::Device => "device",
                AdbState::Offline => "offline",
                AdbState::Unauthorized => "unauthorized",
                AdbState::Missing => "missing",
            };
            eprintln!("android: {}: adb state {label}; waiting", cfg.serial);
            last_state = Some(state);
        }
        if state != AdbState::Unauthorized
            && !cfg.reconnect_hook.trim().is_empty()
            && last_hook.is_none_or(|t| t.elapsed() >= HOOK_EVERY)
        {
            *last_hook = Some(Instant::now());
            run_reconnect_hook(&cfg.reconnect_hook);
        }
        if !sleep_interruptible(wait_delay(attempt), stop, sleep) {
            return false;
        }
        attempt = attempt.saturating_add(1);
    }
}

/// Supervise one device until stopped, a rejected token, or a fatal error.
pub fn supervise(job: Job, stop: Arc<AtomicBool>, hooks: &Hooks) -> StopReason {
    if let Err(e) = check_drive(&job.cfg) {
        eprintln!("android: {}: {e}", job.name);
        (hooks.shutdown)(&job.name);
        return StopReason::Config(e);
    }
    if !job.cfg.token_file.as_os_str().is_empty() {
        if let Err(e) = runner::read_token(&job.cfg.token_file) {
            eprintln!("android: {}: {e}", job.name);
            (hooks.shutdown)(&job.name);
            return StopReason::Config(e);
        }
    }
    let adb = (hooks.make_adb)(&job.cfg.serial, &job.android);
    let mut last_hook: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            (hooks.shutdown)(&job.name);
            return StopReason::Stopped;
        }
        if !wait_online(&adb, &job.cfg, &stop, &hooks.sleep, &mut last_hook) {
            (hooks.shutdown)(&job.name);
            return StopReason::Stopped;
        }
        let boot_id = match adb.boot_id() {
            Ok(id) => id,
            Err(e) => {
                eprintln!("android: {}: cannot read boot id: {e}", job.name);
                if !sleep_interruptible(Duration::from_secs(RETRY_S), &stop, &hooks.sleep) {
                    (hooks.shutdown)(&job.name);
                    return StopReason::Stopped;
                }
                continue;
            }
        };
        let size = adb
            .shell("wm size", Duration::from_secs(5))
            .ok()
            .and_then(|s| parse_wm_size(&s))
            .unwrap_or((0, 0));
        let dev = Arc::new(Device {
            name: job.name.clone(),
            cfg: job.cfg.clone(),
            adb: adb.clone(),
            binding: stand_in_binding(&job.cfg.serial, &boot_id),
            shared: std::sync::Mutex::new(Shared {
                size,
                boot_id_now: Some(boot_id.clone()),
                ..Shared::default()
            }),
            boot_id,
        });
        set_current(dev.clone());
        let args = crate::device_args(&job.android, &job.name, &job.cfg);
        let result = (hooks.run)(&dev, &args);
        if stop.load(Ordering::SeqCst) {
            (hooks.shutdown)(&job.name);
            return StopReason::Stopped;
        }
        match result {
            Ok(()) => {}
            Err(e) => match classify_error(&e) {
                Outcome::AuthRejected => {
                    eprintln!("android: {}: token rejected", job.name);
                    (hooks.shutdown)(&job.name);
                    return StopReason::AuthRejected;
                }
                Outcome::Restart => {
                    eprintln!("android: {}: {e}; restarting", job.name);
                    (hooks.shutdown)(&job.name);
                }
                Outcome::Config => {
                    eprintln!("android: {}: {e}", job.name);
                    (hooks.shutdown)(&job.name);
                    return StopReason::Config(e);
                }
                Outcome::Fatal => {
                    eprintln!("android: {}: {e}", job.name);
                    (hooks.shutdown)(&job.name);
                    return StopReason::Fatal(e);
                }
            },
        }
        if !sleep_interruptible(Duration::from_secs(RETRY_S), &stop, &hooks.sleep) {
            (hooks.shutdown)(&job.name);
            return StopReason::Stopped;
        }
        // A new cycle rebuilds Device and the stand-in binding from the boot id
        // that will be read again after wait_online.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device;
    use crate::testing::FakeAdb;

    fn job() -> Job {
        let cfg = DeviceConfig {
            serial: "100.68.242.35:5555".into(),
            screen: "tablet".into(),
            ..Default::default()
        };
        Job { name: "tab".into(), cfg, android: AndroidConfig::default() }
    }

    fn online_fake() -> Arc<FakeAdb> {
        Arc::new(
            FakeAdb::new()
                .on("get-state", "device\n")
                .on("cat /proc/sys/kernel/random/boot_id", "boot-1\n")
                .on("wm size", "Physical size: 2560x1600\n"),
        )
    }

    #[test]
    fn errors_classify_as_auth_restart_config_or_fatal() {
        assert_eq!(classify_error(AUTH_REJECTED), Outcome::AuthRejected);
        assert_eq!(classify_error("capture_ended: device rebooted"), Outcome::Restart);
        assert_eq!(classify_error("capture_ended: adb device gone (s)"), Outcome::Restart);
        assert_eq!(classify_error("capture_stale: adb offline"), Outcome::Restart);
        assert_eq!(classify_error(&format!("{ADB_OFFLINE}: adb timed out")), Outcome::Restart);
        assert_eq!(classify_error("bad token file"), Outcome::Config);
        assert_eq!(
            classify_error("/tmp/fleet-token-tab must be private: chmod 600 it (it is 644)"),
            Outcome::Config
        );
        assert_eq!(
            classify_error("drive mode from the headless fleet client needs allow_headless_drive"),
            Outcome::Config
        );
        assert_eq!(classify_error("device backend exploded"), Outcome::Fatal);
    }

    #[test]
    fn wait_delay_backs_off_to_sixty_seconds() {
        let secs: Vec<u64> = (0..8).map(|i| wait_delay(i).as_secs()).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn wait_online_connects_and_returns_on_device() {
        let fake = Arc::new(
            FakeAdb::new()
                .on("connect 100.68.242.35:5555", "connected to 100.68.242.35:5555\n")
                .on("get-state", "device\n"),
        );
        let adb = Adb::with_runner("100.68.242.35:5555", fake.clone());
        let mut j = job();
        j.cfg.serial = "100.68.242.35:5555".into();
        let stop = AtomicBool::new(false);
        let mut last_hook = None;
        assert!(wait_online(&adb, &j.cfg, &stop, &|_| {}, &mut last_hook));
        let calls = fake.calls();
        assert!(calls.iter().any(|c| c.contains(&"connect".to_string())));
    }

    #[test]
    fn capture_ended_restarts_with_a_fresh_device_and_thread_local() {
        let fake = online_fake();
        let runs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let shutdowns = Arc::new(std::sync::Mutex::new(0usize));
        let stop = Arc::new(AtomicBool::new(false));
        let runs_c = runs.clone();
        let stop_c = stop.clone();
        let shutdown_c = shutdowns.clone();
        let hooks = Hooks::new(
            move |dev, _args| {
                assert_eq!(dev.binding, stand_in_binding("100.68.242.35:5555", "boot-1"));
                assert_eq!(dev.shared().size, (2560, 1600));
                assert_eq!(device::current().unwrap().name, "tab");
                runs_c.lock().unwrap().push(dev.name.clone());
                if runs_c.lock().unwrap().len() == 1 {
                    Err("capture_ended: device rebooted".into())
                } else {
                    stop_c.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
            move |_| *shutdown_c.lock().unwrap() += 1,
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job(), stop, &hooks);
        assert_eq!(reason, StopReason::Stopped);
        assert_eq!(runs.lock().unwrap().len(), 2);
        assert_eq!(*shutdowns.lock().unwrap(), 2, "one restart cleanup plus the stop");
    }

    #[test]
    fn a_rejected_token_stops_that_device_for_good() {
        let fake = online_fake();
        let runs = Arc::new(std::sync::Mutex::new(0usize));
        let runs_c = runs.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let hooks = Hooks::new(
            move |_, _| {
                *runs_c.lock().unwrap() += 1;
                Err(AUTH_REJECTED.to_string())
            },
            |_| {},
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job(), stop, &hooks);
        assert_eq!(reason, StopReason::AuthRejected);
        assert_eq!(*runs.lock().unwrap(), 1);
    }

    #[test]
    fn a_policy_error_stops_that_device_for_good_as_config() {
        let fake = online_fake();
        let runs = Arc::new(std::sync::Mutex::new(0usize));
        let runs_c = runs.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let hooks = Hooks::new(
            move |_, _| {
                *runs_c.lock().unwrap() += 1;
                Err("token file must be private: chmod 600".into())
            },
            |_| {},
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job(), stop, &hooks);
        assert!(matches!(reason, StopReason::Config(_)), "{reason:?}");
        assert_eq!(*runs.lock().unwrap(), 1);
    }

    #[test]
    fn an_adb_offline_setup_error_restarts_with_a_fresh_setup() {
        let fake = online_fake();
        let runs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let shutdowns = Arc::new(std::sync::Mutex::new(0usize));
        let stop = Arc::new(AtomicBool::new(false));
        let runs_c = runs.clone();
        let stop_c = stop.clone();
        let shutdown_c = shutdowns.clone();
        let hooks = Hooks::new(
            move |dev, _args| {
                runs_c.lock().unwrap().push(dev.binding.pid.to_string());
                if runs_c.lock().unwrap().len() == 1 {
                    Err(format!("{ADB_OFFLINE}: adb timed out during setup"))
                } else {
                    stop_c.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
            move |_| *shutdown_c.lock().unwrap() += 1,
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job(), stop, &hooks);
        assert_eq!(reason, StopReason::Stopped);
        assert_eq!(runs.lock().unwrap().len(), 2);
        assert_eq!(*shutdowns.lock().unwrap(), 2, "one restart cleanup plus the stop");
    }

    #[test]
    fn a_missing_token_file_stops_before_adb_as_config() {
        let fake = online_fake();
        let mut j = job();
        j.cfg.token_file = std::env::temp_dir()
            .join(format!("freefall-android-no-token-{}", std::process::id()));
        let calls = fake.clone();
        let runs = Arc::new(AtomicBool::new(false));
        let runs_c = runs.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let hooks = Hooks::new(
            move |_, _| {
                runs_c.store(true, Ordering::SeqCst);
                Ok(())
            },
            |_| {},
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(j, stop, &hooks);
        assert!(matches!(reason, StopReason::Config(_)), "{reason:?}");
        assert!(!runs.load(Ordering::SeqCst));
        assert!(calls.calls().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_hook_limit_survives_two_wait_online_calls() {
        let marker = std::env::temp_dir().join(format!(
            "freefall-android-hook-across-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let mut j = job();
        j.cfg.serial = "serial".into();
        j.cfg.reconnect_hook = format!("echo ran >> {}", marker.display());
        let mut last_hook = None;
        let offline = Arc::new(FakeAdb::new().on("get-state", "offline\n"));
        let adb = Adb::with_runner("serial", offline);

        // Each wait_online ends after one offline attempt; both are in the same
        // 5-minute window, so only the first one runs the hook.
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_c = stop1.clone();
        assert!(!wait_online(
            &adb,
            &j.cfg,
            &stop1,
            &move |_| {
                stop1_c.store(true, Ordering::SeqCst);
            },
            &mut last_hook,
        ));

        let stop2 = Arc::new(AtomicBool::new(false));
        let stop2_c = stop2.clone();
        assert!(!wait_online(
            &adb,
            &j.cfg,
            &stop2,
            &move |_| {
                stop2_c.store(true, Ordering::SeqCst);
            },
            &mut last_hook,
        ));
        let text = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(text.lines().count(), 1, "hook ran {text:?}");
        assert!(last_hook.is_some());
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn an_already_stopped_flag_never_touches_adb() {
        let fake = online_fake();
        let stop = Arc::new(AtomicBool::new(true));
        let calls = fake.clone();
        let hooks = Hooks::new(|_, _| Ok(()), |_| {})
            .with_sleep(|_| {})
            .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        assert_eq!(supervise(job(), stop, &hooks), StopReason::Stopped);
        assert!(calls.calls().is_empty());
    }
}
