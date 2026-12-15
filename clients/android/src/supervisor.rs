//! Per-device thread loop: wait for adb, build a fresh device/setup, run the
//! fleet client, and decide whether to restart after a session ends.
//!
//! - An ended capture (`capture_ended: ...`, including a rebooted device whose
//!   boot id changed) stops the server for that device and starts the loop
//!   again with a fresh stand-in binding.
//! - A rejected token (`AUTH_REJECTED`) stops that device for good.
//! - Any other error (policy/config, bad token file, remote brain refusal) also
//!   stops that device for good; other devices keep running.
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

use crate::adb::{Adb, AdbState};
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
    /// A policy or config error that a restart cannot fix.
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
    Fatal,
}

/// Classify a `run_fleet` error: a rejected token stops, `capture_ended`
/// restarts with a fresh setup, everything else is fatal for this device.
pub fn classify_error(err: &str) -> Outcome {
    if err.starts_with(AUTH_REJECTED) {
        Outcome::AuthRejected
    } else if is_fatal(err) {
        Outcome::Restart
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
/// on each attempt.
pub fn wait_online(
    adb: &Adb,
    cfg: &DeviceConfig,
    stop: &AtomicBool,
    sleep: &dyn Fn(Duration),
) -> bool {
    let mut attempt = 0u32;
    let mut last_hook: Option<Instant> = None;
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
            last_hook = Some(Instant::now());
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
        return StopReason::Fatal(e);
    }
    let adb = (hooks.make_adb)(&job.cfg.serial, &job.android);
    loop {
        if stop.load(Ordering::SeqCst) {
            (hooks.shutdown)(&job.name);
            return StopReason::Stopped;
        }
        if !wait_online(&adb, &job.cfg, &stop, &hooks.sleep) {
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
            shared: std::sync::Mutex::new(Shared { size, ..Shared::default() }),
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
    fn errors_classify_as_auth_restart_or_fatal() {
        assert_eq!(classify_error(AUTH_REJECTED), Outcome::AuthRejected);
        assert_eq!(classify_error("capture_ended: device rebooted"), Outcome::Restart);
        assert_eq!(classify_error("capture_ended: adb device gone (s)"), Outcome::Restart);
        assert_eq!(classify_error("bad token file"), Outcome::Fatal);
        assert_eq!(classify_error("capture_stale: adb offline"), Outcome::Fatal);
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
        assert!(wait_online(&adb, &j.cfg, &stop, &|_| {}));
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
    fn a_policy_error_stops_that_device_for_good() {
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
        assert!(matches!(reason, StopReason::Fatal(_)));
        assert_eq!(*runs.lock().unwrap(), 1);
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
