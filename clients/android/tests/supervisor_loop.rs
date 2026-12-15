//! Supervisor loop, adb wait/backoff and drive-mode policy tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{AndroidConfig, DeviceConfig, Policy};
use freefall_android::device::{self, stand_in_binding};
use freefall_android::supervisor::{
    HOOK_EVERY, Hooks, Job, Outcome, RETRY_S, StopReason, TCP_OFFLINE_RESET, classify_error,
    drive_allowed, supervise, wait_delay, wait_online,
};
use freefall_android::testing::FakeAdb;
use freefall_android::{device_args, setup_from};
use freefall_client_core::protocol::Mode;
use freefall_client_core::transport::AUTH_REJECTED;

fn job(name: &str, serial: &str) -> Job {
    let cfg = DeviceConfig {
        serial: serial.to_string(),
        screen: "tablet".to_string(),
        policy: Policy::Harmless,
        ..Default::default()
    };
    Job { name: name.to_string(), cfg, android: AndroidConfig::default(), client_toml: None }
}

fn online_fake() -> Arc<FakeAdb> {
    {
        let fake = FakeAdb::new();
        fake.on("get-state", "device\n")
            .on("cat /proc/sys/kernel/random/boot_id", "boot-1\n")
            .on("wm size", "Physical size: 2560x1600\n");
        Arc::new(fake)
    }
}

#[test]
fn capture_ended_restarts_with_a_new_boot_binding_and_stops_are_cleaned_up() {
    struct BootChanging {
        boots: AtomicUsize,
        calls: Mutex<Vec<String>>,
    }
    impl AdbRunner for BootChanging {
        fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            if joined.contains("get-state") {
                Ok(b"device\n".to_vec())
            } else if joined.contains("boot_id") {
                let n = self.boots.fetch_add(1, Ordering::SeqCst);
                Ok(format!("boot-{n}\n").into_bytes())
            } else if joined.contains("wm size") {
                Ok(b"Physical size: 1080x1920\n".to_vec())
            } else {
                Err(format!("unexpected adb call: {joined}"))
            }
        }
    }

    let runner = Arc::new(BootChanging { boots: AtomicUsize::new(0), calls: Mutex::new(Vec::new()) });
    let runs = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let runs_c = runs.clone();
    let stop_c = stop.clone();
    let shutdown_c = shutdowns.clone();
    let hooks = Hooks::new(
        move |dev, _args| {
            let n = runs_c.lock().unwrap().len();
            assert_eq!(dev.name, "tab");
            assert_eq!(dev.shared().size, (1080, 1920));
            assert_eq!(device::current().unwrap().name, "tab");
            assert_eq!(dev.binding, stand_in_binding("100.68.242.35:5555", &format!("boot-{n}")));
            assert_eq!(dev.boot_id, format!("boot-{n}"));
            runs_c.lock().unwrap().push((dev.name.clone(), 0));
            if n == 0 {
                Err("capture_ended: device rebooted".into())
            } else {
                stop_c.store(true, Ordering::SeqCst);
                Ok(())
            }
        },
        move |name| {
            assert_eq!(name, "tab");
            shutdown_c.fetch_add(1, Ordering::SeqCst);
        },
    )
    .with_sleep(|_| {})
    .with_adb(move |serial, _| Adb::with_runner(serial, runner.clone()));

    let reason = supervise(job("tab", "100.68.242.35:5555"), stop, &hooks);
    assert_eq!(reason, StopReason::Stopped);
    assert_eq!(runs.lock().unwrap().len(), 2);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 2, "restart cleanup plus final stop");
}

#[test]
fn ok_sessions_restart_after_the_retry_delay_until_stopped() {
    let fake = online_fake();
    let runs = Arc::new(AtomicUsize::new(0));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let runs_c = runs.clone();
    let stop_c = stop.clone();
    let sleeps_c = sleeps.clone();
    let shutdown_c = shutdowns.clone();
    let hooks = Hooks::new(
        move |_, _| {
            let n = runs_c.fetch_add(1, Ordering::SeqCst);
            if n >= 1 {
                stop_c.store(true, Ordering::SeqCst);
            }
            Ok(())
        },
        move |_| {
            shutdown_c.fetch_add(1, Ordering::SeqCst);
        },
    )
    .with_sleep(move |d| sleeps_c.lock().unwrap().push(d))
    .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));

    let reason = supervise(job("tab", "100.68.242.35:5555"), stop, &hooks);
    assert_eq!(reason, StopReason::Stopped);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(
        shutdowns.load(Ordering::SeqCst),
        2,
        "an Ok session runs the shutdown hook before the retry delay, plus the final stop"
    );
    assert!(sleeps.lock().unwrap().iter().any(|d| *d <= Duration::from_secs(RETRY_S)));
}

#[test]
fn auth_rejected_config_and_explicit_fatal_errors_stop_that_device_without_retry() {
    for (err, expected) in [
        (AUTH_REJECTED.to_string(), StopReason::AuthRejected),
        ("token file must be private: chmod 600".to_string(), StopReason::Config(String::new())),
        ("fatal: unrecoverable setup".to_string(), StopReason::Fatal(String::new())),
    ] {
        let fake = online_fake();
        let runs = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let runs_c = runs.clone();
        let shutdown_c = shutdowns.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let err_c = err.clone();
        let hooks = Hooks::new(
            move |_, _| {
                runs_c.fetch_add(1, Ordering::SeqCst);
                Err(err_c.clone())
            },
            move |_| {
                shutdown_c.fetch_add(1, Ordering::SeqCst);
            },
        )
        .with_sleep(|_| {})
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job("tab", "100.68.242.35:5555"), stop, &hooks);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{err}");
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1, "{err}");
        match expected {
            StopReason::AuthRejected => assert_eq!(reason, StopReason::AuthRejected, "{err}"),
            StopReason::Config(_) => assert!(matches!(reason, StopReason::Config(_)), "{reason:?}"),
            StopReason::Fatal(_) => assert!(matches!(reason, StopReason::Fatal(_)), "{reason:?}"),
            _ => unreachable!(),
        }
    }
}

#[test]
fn unexpected_setup_and_tool_errors_restart_the_device_with_backoff() {
    for err in [
        "scrcpy push failed: permission denied",
        "uiautomator dump: unexpected output",
        "am start: SecurityException",
        "some other unexpected error",
    ] {
        let fake = online_fake();
        let runs = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let runs_c = runs.clone();
        let stop_c = stop.clone();
        let shutdown_c = shutdowns.clone();
        let sleeps_c = sleeps.clone();
        let err_c = err.to_string();
        let hooks = Hooks::new(
            move |_, _| {
                let n = runs_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(err_c.clone())
                } else {
                    stop_c.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
            move |_| {
                shutdown_c.fetch_add(1, Ordering::SeqCst);
            },
        )
        .with_sleep(move |d| sleeps_c.lock().unwrap().push(d))
        .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
        let reason = supervise(job("tab", "100.68.242.35:5555"), stop, &hooks);
        assert_eq!(reason, StopReason::Stopped, "{err}");
        assert_eq!(runs.load(Ordering::SeqCst), 2, "{err}");
        assert_eq!(shutdowns.load(Ordering::SeqCst), 2, "{err}");
        assert!(
            sleeps.lock().unwrap().iter().any(|d| *d <= Duration::from_secs(RETRY_S)),
            "{err}: restart wait missing"
        );
    }
}

#[test]
fn adb_offline_setup_errors_restart_the_device() {
    let fake = online_fake();
    let runs = Arc::new(AtomicUsize::new(0));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let runs_c = runs.clone();
    let stop_c = stop.clone();
    let shutdown_c = shutdowns.clone();
    let hooks = Hooks::new(
        move |_, _| {
            let n = runs_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err("adb_offline: adb timed out".into())
            } else {
                stop_c.store(true, Ordering::SeqCst);
                Ok(())
            }
        },
        move |_| {
            shutdown_c.fetch_add(1, Ordering::SeqCst);
        },
    )
    .with_sleep(|_| {})
    .with_adb(move |serial, _| Adb::with_runner(serial, fake.clone()));
    let reason = supervise(job("tab", "100.68.242.35:5555"), stop, &hooks);
    assert_eq!(reason, StopReason::Stopped);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
}

#[test]
fn error_classification_matches_the_supervisor_rules() {
    assert_eq!(classify_error(AUTH_REJECTED), Outcome::AuthRejected);
    assert_eq!(classify_error("capture_ended: device rebooted"), Outcome::Restart);
    assert_eq!(classify_error("capture_ended: adb device gone (serial)"), Outcome::Restart);
    assert_eq!(
        classify_error("/tmp/fleet-token-tab does not hold a fleet token (hex from `freefall fleet token`)"),
        Outcome::Config
    );
    assert_eq!(
        classify_error("a brain on another machine needs a fleet token (--token-file)"),
        Outcome::Config
    );
    assert_eq!(
        classify_error("the brain is not on a tailnet address (100.64.0.0/10, fd7a:115c:a1e0::/48); pass --allow-remote-brain to connect anyway"),
        Outcome::Config
    );
    assert_eq!(classify_error("device backend token error"), Outcome::Restart);
    assert_eq!(classify_error("scrcpy push failed: permission denied"), Outcome::Restart);
    assert_eq!(classify_error("uiautomator dump: unexpected output"), Outcome::Restart);
    assert_eq!(classify_error("capture_stale: adb offline"), Outcome::Restart);
    assert_eq!(classify_error("adb_offline: timed out"), Outcome::Restart);
    assert_eq!(
        classify_error("adb_timeout: /usr/bin/adb timed out after 5.0s"),
        Outcome::Restart
    );
    assert_eq!(classify_error("fatal: unrecoverable setup"), Outcome::Fatal);
}

#[test]
fn wait_delay_backs_off_and_caps_at_sixty_seconds() {
    let secs: Vec<u64> = (0..9).map(|i| wait_delay(i).as_secs()).collect();
    assert_eq!(secs, [2, 4, 8, 16, 32, 60, 60, 60, 60]);
}

#[test]
fn wait_online_connects_tcp_serials_and_records_backoff() {
    struct Flaky {
        states: AtomicUsize,
        calls: Mutex<Vec<String>>,
    }
    impl AdbRunner for Flaky {
        fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            if joined.contains("connect ") {
                Ok(b"connected to 100.68.242.35:5555\n".to_vec())
            } else if joined.contains("get-state") {
                let n = self.states.fetch_add(1, Ordering::SeqCst);
                if n < 2 { Ok(b"offline\n".to_vec()) } else { Ok(b"device\n".to_vec()) }
            } else {
                Err(format!("unexpected: {joined}"))
            }
        }
    }
    let runner = Arc::new(Flaky { states: AtomicUsize::new(0), calls: Mutex::new(Vec::new()) });
    let adb = Adb::with_runner("100.68.242.35:5555", runner.clone());
    let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let sleeps_c = sleeps.clone();
    let stop = AtomicBool::new(false);
    let mut last_hook = None;
    let j = job("tab", "100.68.242.35:5555");
    assert!(wait_online(
        &adb,
        &j.cfg,
        &stop,
        &move |d| sleeps_c.lock().unwrap().push(d),
        &mut last_hook
    ));
    let sleeps = sleeps.lock().unwrap().clone();
    let total: Duration = sleeps.iter().sum();
    assert_eq!(total, Duration::from_secs(2 + 4));
    assert!(sleeps.iter().all(|d| *d <= Duration::from_millis(100)));
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|c| c.contains("connect ")).count(), 3);
    assert_eq!(calls.iter().filter(|c| c.contains("get-state")).count(), 3);
}

#[test]
fn wait_online_disconnects_a_tcp_serial_stuck_offline_and_reconnects() {
    struct StuckOffline {
        states: AtomicUsize,
        calls: Mutex<Vec<String>>,
    }
    impl AdbRunner for StuckOffline {
        fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            if joined.starts_with("disconnect ") {
                Ok(b"disconnected 100.68.242.35:5555\n".to_vec())
            } else if joined.starts_with("connect ") {
                Ok(b"connected to 100.68.242.35:5555\n".to_vec())
            } else if joined.contains("get-state") {
                let n = self.states.fetch_add(1, Ordering::SeqCst);
                if (n as u32) < TCP_OFFLINE_RESET {
                    Ok(b"offline\n".to_vec())
                } else {
                    Ok(b"device\n".to_vec())
                }
            } else {
                Err(format!("unexpected: {joined}"))
            }
        }
    }
    let runner = Arc::new(StuckOffline { states: AtomicUsize::new(0), calls: Mutex::new(Vec::new()) });
    let adb = Adb::with_runner("100.68.242.35:5555", runner.clone());
    let stop = AtomicBool::new(false);
    let mut last_hook = None;
    let j = job("tab", "100.68.242.35:5555");
    assert!(wait_online(&adb, &j.cfg, &stop, &|_| {}, &mut last_hook));
    let calls = runner.calls.lock().unwrap();
    let disconnects: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.as_str() == "disconnect 100.68.242.35:5555")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(disconnects.len(), 1, "{calls:?}");
    assert!(calls[disconnects[0] + 1].starts_with("connect "), "{calls:?}");
    let get_states = calls.iter().filter(|c| c.contains("get-state")).count();
    assert_eq!(get_states, TCP_OFFLINE_RESET as usize + 1, "{calls:?}");
}

#[test]
fn wait_online_stops_when_the_flag_is_set_during_backoff() {
    let fake = Arc::new(FakeAdb::new());
    fake.on("get-state", "offline\n");
    let adb = Adb::with_runner("100.68.242.35:5555", fake.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let mut last_hook = None;
    let j = job("tab", "100.68.242.35:5555");
    assert!(!wait_online(&adb, &j.cfg, &stop, &move |_| {
        stop_c.store(true, Ordering::SeqCst);
    }, &mut last_hook));
    assert_eq!(fake.calls().len(), 2, "connect and one get-state");
}

#[cfg(unix)]
#[test]
fn reconnect_hook_runs_at_most_once_per_five_minutes() {
    let marker = std::env::temp_dir().join(format!("freefall-android-hook-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let fake = Arc::new(FakeAdb::new());
    fake.on("get-state", "offline\n");
    let adb = Adb::with_runner("serial", fake);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let mut j = job("tab", "serial");
    j.cfg.reconnect_hook = format!("echo ran >> {}", marker.display());
    let sleeps = Arc::new(AtomicUsize::new(0));
    let sleeps_c = sleeps.clone();
    let mut last_hook = None;
    assert!(!wait_online(&adb, &j.cfg, &stop, &move |_| {
        let n = sleeps_c.fetch_add(1, Ordering::SeqCst);
        if n >= 2 {
            stop_c.store(true, Ordering::SeqCst);
        }
    }, &mut last_hook));
    let text = std::fs::read_to_string(&marker).unwrap_or_default();
    assert_eq!(text.lines().count(), 1, "hook ran {text:?}");
    assert!(HOOK_EVERY >= Duration::from_secs(300));

    // A second wait_online within the same 5-minute window does not run it again.
    let stop2 = Arc::new(AtomicBool::new(false));
    let stop2_c = stop2.clone();
    assert!(!wait_online(&adb_offline(), &j.cfg, &stop2, &move |_| {
        stop2_c.store(true, Ordering::SeqCst);
    }, &mut last_hook));
    let text = std::fs::read_to_string(&marker).unwrap_or_default();
    assert_eq!(text.lines().count(), 1, "hook ran twice {text:?}");
    let _ = std::fs::remove_file(&marker);
}

#[cfg(unix)]
fn adb_offline() -> Adb {
    {
        let fake = Arc::new(FakeAdb::new());
        fake.on("get-state", "offline\n");
        Adb::with_runner("serial", fake)
    }
}

#[cfg(unix)]
#[test]
fn drive_mode_needs_allow_headless_drive_in_client_toml() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("freefall-android-drive-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("client.toml");
    let write = |text: &str, mode: u32| {
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    let dry = DeviceConfig { mode: Mode::DryRun, ..Default::default() };
    assert!(drive_allowed(&dry, &path).is_ok());

    let drive = DeviceConfig { mode: Mode::Drive, ..Default::default() };
    write("[client]\nallow_headless_drive = true\n", 0o600);
    assert!(drive_allowed(&drive, &path).is_ok());

    write("[client]\nallow_headless_drive = false\n", 0o600);
    let err = drive_allowed(&drive, &path).unwrap_err();
    assert!(err.contains("allow_headless_drive"), "{err}");

    write("[client]\nallow_headless_drive = true\n", 0o644);
    let err = drive_allowed(&drive, &path).unwrap_err();
    assert!(err.contains("0600") || err.contains("private"), "{err}");

    assert!(drive_allowed(&drive, Path::new("/nonexistent/client.toml")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drive_device_stops_before_adb_when_headless_drive_is_not_allowed() {
    struct StopOnGetState {
        stop: Arc<AtomicBool>,
        calls: Mutex<Vec<String>>,
    }
    impl AdbRunner for StopOnGetState {
        fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            if joined.contains("get-state") {
                // If the policy check regressed and reached adb, stop the loop
                // so the test fails on its assertions instead of hanging.
                self.stop.store(true, Ordering::SeqCst);
                return Err("error: device 'serial' not found".into());
            }
            Err(format!("unexpected adb call: {joined}"))
        }
    }

    let mut j = job("oppo", "serial");
    j.cfg.mode = Mode::Drive;
    j.cfg.policy = Policy::Playground;
    j.client_toml = Some(std::env::temp_dir().join(format!(
        "freefall-android-no-client-toml-{}.toml",
        std::process::id()
    )));
    let stop = Arc::new(AtomicBool::new(false));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let shutdown_c = shutdowns.clone();
    let runner = Arc::new(StopOnGetState { stop: stop.clone(), calls: Mutex::new(Vec::new()) });
    let calls = runner.clone();
    let hooks = Hooks::new(|_, _| Ok(()), move |_| {
        shutdown_c.fetch_add(1, Ordering::SeqCst);
    })
    .with_sleep(|_| {})
    .with_adb(move |serial, _| Adb::with_runner(serial, runner.clone()));
    let reason = supervise(j, stop, &hooks);
    assert!(matches!(reason, StopReason::Config(ref e) if e.contains("allow_headless_drive")), "{reason:?}");
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    assert!(calls.calls.lock().unwrap().is_empty(), "drive policy check must stop before adb");
}

#[test]
fn device_args_and_setup_use_the_per_device_machine_token_and_binding() {
    let fake = online_fake();
    let cfg = DeviceConfig {
        serial: "s".into(),
        screen: "phone".into(),
        token_file: PathBuf::from("/tmp/fleet-token-oppo"),
        mode: Mode::Drive,
        policy: Policy::Playground,
        ..Default::default()
    };
    let android = AndroidConfig { brain: "ws://127.0.0.1:8765/v1/session".into(), ..AndroidConfig::default() };
    let args = device_args(&android, "oppo", &cfg);
    assert_eq!(args.machine.as_deref(), Some("oppo"));
    assert_eq!(args.private.as_deref(), Some("android-oppo"));
    assert_eq!(args.token_file.as_deref(), Some(Path::new("/tmp/fleet-token-oppo")));
    assert!(args.fleet);
    assert!(!args.requests);
    assert!(!args.interactive_approval);
    assert!(args.drive_consent);
    assert_eq!(args.mode, Mode::Drive);
    assert_eq!(args.brain, android.brain);
    assert_eq!(args.display, 1);

    let mut dry = cfg.clone();
    dry.mode = Mode::DryRun;
    assert!(!device_args(&android, "mediabox", &dry).drive_consent);

    let dev = Arc::new(freefall_android::device::Device {
        name: "oppo".into(),
        cfg: cfg.clone(),
        adb: fake.adb("s"),
        binding: stand_in_binding("s", "boot-1"),
        shared: Mutex::new(Default::default()),
        boot_id: "boot-1".into(),
    });
    let (backends, _handles) = freefall_client_core::fakes::backends(Some(dev.binding));
    let setup = setup_from(&dev, backends, |_| Ok("noop"));
    assert_eq!(setup.binding, Some(dev.binding));
    assert_eq!(setup.screen_names, vec![(1, "phone".to_string())]);
    assert_eq!(setup.launcher.unwrap()("x").unwrap(), "noop");
}
