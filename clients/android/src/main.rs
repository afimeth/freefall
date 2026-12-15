//! `freefall-android [--config PATH] [--only NAME[,NAME]] [--check]`
//!
//! Loads `~/.config/freefall/android.toml`, starts one supervisor thread per
//! enabled device, installs SIGTERM/SIGINT handling, and exits:
//! - 0 on SIGTERM/SIGINT;
//! - 2 on a config/CLI error, or when every device stopped on a
//!   config/policy refusal or rejected token without a fatal/stopped result
//!   (so systemd's RestartPreventExitStatus applies);
//! - 3 when every device stopped because the brain rejected its token;
//! - 1 for any other all-devices-stopped failure (including any Fatal).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use freefall_android::adb::{Adb, AdbState};
use freefall_android::config::{AndroidConfig, Config, DeviceConfig, expand_path};
use freefall_android::supervisor::{Hooks, Job, StopReason, supervise};
use freefall_android::{CLIENT_NAME, device_setup};
use freefall_client_core::runner;

const USAGE: &str =
    "usage: freefall-android [--config PATH] [--only NAME[,NAME]] [--check]";

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// `--check` timeout for one screencap; a slow tablet takes about 5 s.
const CHECK_SCREENCAP_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signals() {
    unsafe {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

#[cfg(not(unix))]
fn install_signals() {}

#[derive(Debug, Clone, PartialEq)]
struct Cli {
    config: PathBuf,
    only: Option<Vec<String>>,
    check: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Parsed {
    Run(Cli),
    Help,
}

fn parse_cli(args: &[String]) -> Result<Parsed, String> {
    let mut config: Option<PathBuf> = None;
    let mut only: Option<Vec<String>> = None;
    let mut check = false;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--config" => {
                let v = it.next().ok_or("--config needs a path")?;
                config = Some(expand_path(v));
            }
            "--only" => {
                let v = it.next().ok_or("--only needs NAME[,NAME]")?;
                let names: Vec<String> = v
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if names.is_empty() {
                    return Err("--only needs at least one device name".into());
                }
                only = Some(names);
            }
            "--check" => check = true,
            "--help" | "-h" => return Ok(Parsed::Help),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    let config = match config {
        Some(p) => p,
        None => runner::config_path("android.toml")
            .ok_or("cannot find the config directory (HOME is not set)")?,
    };
    Ok(Parsed::Run(Cli { config, only, check }))
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli(&argv) {
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(Parsed::Run(c)) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let config = match Config::load(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let selected = match config.select(cli.only.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if cli.check {
        return run_check(&config, &selected);
    }
    run_supervisor(&config, &selected)
}

fn state_name(state: AdbState) -> &'static str {
    match state {
        AdbState::Device => "device",
        AdbState::Offline => "offline",
        AdbState::Unauthorized => "unauthorized",
        AdbState::Missing => "missing",
    }
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
}

/// `--check`: `adb get-state` and one screencap per selected device, a table,
/// and exit without joining the fleet. No device input is sent.
fn run_check(config: &Config, selected: &[(&str, &DeviceConfig)]) -> i32 {
    println!(
        "{:<10} {:<24} {:<13} {:<11} {:<8} SCREENSHOT",
        "MACHINE", "SERIAL", "STATE", "POLICY", "MODE"
    );
    let mut all_ok = true;
    for (name, cfg) in selected {
        let adb = Adb::new(&config.android.adb, &cfg.serial);
        if cfg.serial.contains(':') {
            let _ = adb.connect();
        }
        let state = adb.state();
        let (shot, ok) = if state == AdbState::Device {
            let started = Instant::now();
            match adb.exec_out("screencap -p", CHECK_SCREENCAP_TIMEOUT) {
                Ok(bytes) if is_png(&bytes) => (
                    format!("ok ({} bytes, {:.1}s)", bytes.len(), started.elapsed().as_secs_f64()),
                    true,
                ),
                Ok(bytes) => (format!("bad screencap ({} bytes)", bytes.len()), false),
                Err(e) => (format!("failed: {e}"), false),
            }
        } else {
            ("not connected".to_string(), false)
        };
        all_ok &= ok;
        println!(
            "{:<10} {:<24} {:<13} {:<11} {:<8} {}",
            name,
            cfg.serial,
            state_name(state),
            cfg.policy.as_str(),
            cfg.mode.as_str(),
            shot
        );
    }
    if all_ok { 0 } else { 1 }
}

fn default_hooks(android: AndroidConfig) -> Hooks {
    let run_android = android.clone();
    let serials = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, String>::new()));
    let run_serials = serials.clone();
    let run = move |dev: &Arc<freefall_android::device::Device>, args: &runner::Args| {
        run_serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dev.name.clone(), dev.adb.serial().to_string());
        let setup = device_setup(dev, &run_android)?;
        freefall_client_core::fleet::run_fleet(CLIENT_NAME, args, setup)
    };
    let shutdown = move |name: &str| {
        let serial = serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        if let Some(serial) = serial {
            freefall_android::scrcpy::stop_serial(&serial);
        }
        eprintln!("android: {name}: stopped");
    };
    Hooks::new(run, shutdown)
}

/// Process exit code once every selected device thread has ended (or a
/// signal stopped the process). Split out so the policy is unit-tested.
fn exit_code(results: &[StopReason], signalled: bool) -> i32 {
    if signalled {
        return 0;
    }
    if results.is_empty() {
        return 1;
    }
    if results.iter().all(|r| *r == StopReason::Stopped) {
        return 0;
    }
    if results.iter().all(|r| *r == StopReason::AuthRejected) {
        return 3;
    }
    // A mixed or all-config set of permanent refusals stops the process for
    // good; never return 1 (which systemd would restart every 5 s).
    if results
        .iter()
        .all(|r| matches!(r, StopReason::AuthRejected | StopReason::Config(_)))
    {
        return 2;
    }
    1
}

/// Signal cleanup runs even when a device thread is blocked inside a fleet
/// session: the supervisor threads get a short grace period to run their own
/// shutdown hooks, then the process exits 0.
fn cleanup_after_signal() {
    freefall_android::scrcpy::shutdown_all();
    eprintln!("android: signal received; stopped scrcpy servers");
}

fn run_supervisor(config: &Config, selected: &[(&str, &DeviceConfig)]) -> i32 {
    install_signals();
    let stop = Arc::new(AtomicBool::new(false));
    let names: Vec<&str> = selected.iter().map(|(n, _)| *n).collect();
    eprintln!("android: starting {} device(s): {}", names.len(), names.join(", "));
    let (tx, rx) = mpsc::channel::<(String, StopReason)>();
    for &(name, cfg) in selected {
        let name = name.to_string();
        let job = Job {
            name: name.clone(),
            cfg: cfg.clone(),
            android: config.android.clone(),
            client_toml: None,
        };
        let stop = stop.clone();
        let tx = tx.clone();
        let hooks_android = config.android.clone();
        let thread_name = format!("android-{name}");
        let display_name = name.clone();
        let spawned = std::thread::Builder::new().name(thread_name).spawn(move || {
            let hooks = default_hooks(hooks_android);
            let reason = supervise(job, stop, &hooks);
            let _ = tx.send((name, reason));
        });
        if let Err(e) = spawned {
            eprintln!("android: {display_name}: cannot start thread: {e}");
        }
    }
    drop(tx);
    let mut results = Vec::new();
    loop {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
            // Give supervisors a moment to finish their in-loop shutdown hooks,
            // then exit even if a thread is blocked in run_fleet.
            let grace = Instant::now() + Duration::from_millis(700);
            while Instant::now() < grace {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok((name, reason)) => {
                        eprintln!("android: {name}: ended ({reason:?})");
                        results.push(reason);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            cleanup_after_signal();
            eprintln!("android: stopped");
            return exit_code(&results, true);
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((name, reason)) => {
                eprintln!("android: {name}: ended ({reason:?})");
                results.push(reason);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let code = exit_code(&results, STOP_REQUESTED.load(Ordering::SeqCst));
    if code == 3 {
        eprintln!("android: every device stopped on a rejected token");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn cli_flags_parse_and_reject_bad_usage() {
        let p = parse_cli(&s(&["--config", "/tmp/a.toml", "--only", "oppo, tab", "--check"])).unwrap();
        let Parsed::Run(c) = p else { panic!("expected run") };
        assert_eq!(c.config, PathBuf::from("/tmp/a.toml"));
        assert_eq!(c.only, Some(vec!["oppo".to_string(), "tab".to_string()]));
        assert!(c.check);
        assert_eq!(parse_cli(&s(&["--help"])).unwrap(), Parsed::Help);
        assert!(parse_cli(&s(&["--config"])).is_err());
        assert!(parse_cli(&s(&["--only"])).is_err());
        assert!(parse_cli(&s(&["--only", ",,"])).is_err());
        assert!(parse_cli(&s(&["--bogus"])).is_err());
    }

    #[test]
    fn png_signature_check_rejects_empty_and_other_output() {
        assert!(is_png(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
        assert!(!is_png(b""));
        assert!(!is_png(b"not png"));
    }

    #[test]
    fn exit_codes_follow_the_supervisor_policy() {
        use StopReason::*;
        assert_eq!(exit_code(&[Config("x".into()), Config("y".into())], false), 2);
        assert_eq!(exit_code(&[Config("x".into()), AuthRejected], false), 2);
        assert_eq!(exit_code(&[AuthRejected, Config("x".into()), Config("y".into())], false), 2);
        assert_eq!(exit_code(&[Config("x".into()), Fatal("other".into())], false), 1);
        assert_eq!(exit_code(&[AuthRejected, AuthRejected], true), 0);
        assert_eq!(exit_code(&[AuthRejected, AuthRejected], false), 3);
        assert_eq!(exit_code(&[AuthRejected, Fatal("policy".into())], false), 1);
        assert_eq!(exit_code(&[Fatal("only".into())], false), 1);
        assert_eq!(exit_code(&[Config("x".into()), Stopped], false), 1);
        assert_eq!(exit_code(&[Stopped], false), 0);
        assert_eq!(exit_code(&[], false), 1);
    }

    #[test]
    fn check_screencap_timeout_has_room_for_a_slow_device() {
        assert!(CHECK_SCREENCAP_TIMEOUT >= Duration::from_secs(15));
    }

    #[test]
    fn hooks_build_args_with_the_device_machine_and_token() {
        let android = AndroidConfig::default();
        let cfg = DeviceConfig {
            serial: "s".into(),
            screen: "phone".into(),
            token_file: PathBuf::from("/tmp/token-oppo"),
            mode: freefall_client_core::protocol::Mode::Drive,
            ..Default::default()
        };
        let args = freefall_android::device_args(&android, "oppo", &cfg);
        assert_eq!(args.machine.as_deref(), Some("oppo"));
        assert_eq!(args.token_file.as_deref(), Some(std::path::Path::new("/tmp/token-oppo")));
        assert_eq!(args.private.as_deref(), Some("android-oppo"));
        assert!(args.fleet && !args.requests && args.drive_consent);
        assert_eq!(args.brain, android.brain);
        assert_eq!(args.mode, cfg.mode);
    }
}
