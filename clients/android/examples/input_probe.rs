//! Live input probe for package B.
//!
//! Captures the initial screen/focus, runs a small list of steps through the
//! same safety checks and safe entry points the fleet uses, and always stops
//! every scrcpy server it started.
//!
//! Example (tab, harmless):
//!   cargo run --locked -p freefall-android --example input_probe -- \
//!     --serial 100.68.242.35:5555 --policy harmless \
//!     --open-allow com.android.settings,com.android.calculator2,com.android.deskclock \
//!     -- "open Settings" "open Calculator" "key home"

use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::Adb;
use freefall_android::capture;
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{self, Device, Shared};
use freefall_android::input::{self, AndroidInput};
use freefall_android::keys;
use freefall_android::launch;
use freefall_android::scrcpy;
use freefall_client_core::backend::Input;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

struct StopAll;

impl Drop for StopAll {
    fn drop(&mut self) {
        // Let the control socket drain the last injected event before the
        // server is told to exit (the fleet keeps the server open).
        std::thread::sleep(Duration::from_millis(250));
        scrcpy::stop_all();
    }
}

#[derive(Debug)]
struct Opts {
    serial: String,
    policy: Policy,
    open_allow: Vec<String>,
    scrcpy_server: String,
    scrcpy_version: String,
    adb_bin: String,
    steps: Vec<String>,
}

fn usage() -> &'static str {
    "usage: input_probe --serial SERIAL [--policy observe|nav-only|harmless|playground] \
     [--open-allow pkg,pkg] [--scrcpy-server PATH] [--scrcpy-version 5.1] \
     [--adb PATH] -- \"open Settings\" \"key home\" ...\n\
     --policy defaults to observe and is required for input steps"
}

fn step_is_input(step: &str) -> bool {
    let step = step.trim();
    let (verb, _) = step.split_once(char::is_whitespace).unwrap_or((step, ""));
    !matches!(verb, "focus" | "wait")
}

fn parse_policy(s: &str) -> Result<Policy, String> {
    match s {
        "observe" => Ok(Policy::Observe),
        "nav-only" | "nav_only" | "navonly" => Ok(Policy::NavOnly),
        "harmless" => Ok(Policy::Harmless),
        "playground" => Ok(Policy::Playground),
        other => Err(format!("unknown policy {other}")),
    }
}

fn parse_args() -> Result<Opts, String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from<I: Iterator<Item = String>>(args: I) -> Result<Opts, String> {
    let mut opts = Opts {
        serial: String::new(),
        policy: Policy::Observe,
        open_allow: Vec::new(),
        scrcpy_server: "/usr/share/scrcpy/scrcpy-server".into(),
        scrcpy_version: "5.1".into(),
        adb_bin: "/usr/bin/adb".into(),
        steps: Vec::new(),
    };
    let mut policy_explicit = false;
    let mut args = args;
    let mut after_dashdash = false;
    while let Some(arg) = args.next() {
        if after_dashdash {
            opts.steps.push(arg);
            continue;
        }
        if arg == "--" {
            after_dashdash = true;
            continue;
        }
        let mut value = |name: &str| {
            args.next().ok_or_else(|| format!("missing value for {name}"))
        };
        match arg.as_str() {
            "--serial" => opts.serial = value("--serial")?,
            "--policy" => {
                opts.policy = parse_policy(&value("--policy")?)?;
                policy_explicit = true;
            }
            "--open-allow" => {
                opts.open_allow = value("--open-allow")?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "--scrcpy-server" => opts.scrcpy_server = value("--scrcpy-server")?,
            "--scrcpy-version" => opts.scrcpy_version = value("--scrcpy-version")?,
            "--adb" => opts.adb_bin = value("--adb")?,
            "-h" | "--help" => return Err(usage().into()),
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            other => opts.steps.push(other.to_string()),
        }
    }
    if opts.serial.is_empty() {
        return Err(format!("missing --serial\n{}", usage()));
    }
    if opts.steps.is_empty() {
        return Err(format!("no steps given\n{}", usage()));
    }
    if !policy_explicit && opts.steps.iter().any(|s| step_is_input(s)) {
        return Err(format!("missing --policy: input steps need an explicit --policy\n{}", usage()));
    }
    Ok(opts)
}

fn png_size(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("not a PNG".into());
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if w == 0 || h == 0 {
        return Err("empty PNG".into());
    }
    Ok((w, h))
}

fn run(opts: &Opts, _guard: &StopAll) -> Result<(), String> {
    let mut cfg = DeviceConfig {
        serial: opts.serial.clone(),
        policy: opts.policy,
        open_allow: opts.open_allow.clone(),
        scrcpy_server: opts.scrcpy_server.clone().into(),
        scrcpy_version: opts.scrcpy_version.clone(),
        ..DeviceConfig::default()
    };
    cfg.compose_guard_px = 300;
    let adb = Adb::new(Path::new(&opts.adb_bin), &opts.serial);
    let boot_id = adb.boot_id().unwrap_or_default();
    let binding = TargetBinding { pid: 1, start_time: 1 };
    let dev = Arc::new(Device {
        name: "probe".into(),
        cfg,
        adb,
        binding,
        shared: Mutex::new(Shared::default()),
        boot_id,
    });

    let png = dev.adb.exec_out("screencap -p", Duration::from_secs(6))?;
    let size = png_size(&png)?;
    let thumb = capture::fresh_thumb(&dev)?;
    let focus = dev.adb.focus()?;
    {
        let mut shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.size = size;
        shared.last_thumb = Some(thumb);
        shared.focus = focus.clone();
    }
    device::set_current(dev.clone());
    println!(
        "device {} policy {:?} size {}x{} focus {:?}",
        opts.serial,
        opts.policy,
        size.0,
        size.1,
        focus.as_deref().unwrap_or("none")
    );

    for raw in &opts.steps {
        let step = raw.trim();
        let (verb, rest) = step.split_once(char::is_whitespace).unwrap_or((step, ""));
        let rest = rest.trim();
        let outcome = match verb {
            "open" => {
                if rest.is_empty() {
                    Err("open needs an app name".to_string())
                } else {
                    launch::open_app(rest)
                }
            }
            "home" => input::safe_key(&dev, keys::HOME, 0),
            "back" => input::safe_key(&dev, keys::BACK, 0),
            "key" => match keys::lookup(rest) {
                Some(k) => input::safe_key(&dev, k.code, k.meta),
                None => Err(format!("unknown_key: {rest}")),
            },
            "tap" => {
                let nums: Vec<i32> = parse_nums(rest)?;
                if nums.len() != 2 {
                    Err("tap needs X Y".into())
                } else {
                    input::safe_tap(&dev, nums[0], nums[1], None)
                }
            }
            "swipe" => {
                let nums: Vec<i32> = parse_nums(rest)?;
                if nums.len() < 4 || nums.len() > 5 {
                    Err("swipe needs X1 Y1 X2 Y2 [MS]".into())
                } else {
                    let ms = if nums.len() == 5 { nums[4].max(1) as u64 } else { 300 };
                    input::safe_swipe(&dev, (nums[0], nums[1]), (nums[2], nums[3]), ms)
                }
            }
            "text" => input::safe_text(&dev, rest),
            "scroll" => {
                let nums: Vec<i64> = parse_nums(rest)?;
                if nums.len() != 4 {
                    Err("scroll needs X Y DX DY".into())
                } else {
                    let mut inp = AndroidInput::new(dev.clone());
                    inp.post(
                        &[
                            PlannedEvent::MouseMove { x: nums[0] as f64, y: nums[1] as f64 },
                            PlannedEvent::Scroll { dx: nums[2], dy: nums[3] },
                        ],
                        Mode::Drive,
                        None,
                    )
                }
            }
            "wait" => {
                let ms: u64 = rest.parse().map_err(|_| format!("bad wait ms {rest}"))?;
                std::thread::sleep(Duration::from_millis(ms));
                Ok("wait")
            }
            "focus" => match dev.adb.focus() {
                Ok(f) => {
                    println!("step focus -> {:?}", f.as_deref().unwrap_or("none"));
                    Ok("focus")
                }
                Err(e) => Err(e),
            },
            other => Err(format!("unknown step {other}")),
        };
        match outcome {
            Ok(via) => println!("step {step:?} -> {via}"),
            Err(e) => {
                println!("step {step:?} -> REFUSED: {e}");
                return Err(e);
            }
        }
    }
    println!("final focus {:?}", dev.adb.focus().ok().flatten().as_deref().unwrap_or("none"));
    Ok(())
}

fn parse_nums<T: std::str::FromStr>(rest: &str) -> Result<Vec<T>, String> {
    rest.split_whitespace()
        .map(|t| t.parse::<T>().map_err(|_| format!("bad number {t}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn defaults_to_observe_and_requires_explicit_policy_for_input() {
        let err = parse_args_from(args(&["--serial", "s", "--", "tap 1 2"])).unwrap_err();
        assert!(err.contains("missing --policy"), "{err}");
        let err = parse_args_from(args(&["--serial", "s", "--", "open Settings"])).unwrap_err();
        assert!(err.contains("missing --policy"), "{err}");

        let read_only = parse_args_from(args(&["--serial", "s", "--", "focus"])).unwrap();
        assert_eq!(read_only.policy, Policy::Observe);

        let explicit = parse_args_from(args(&[
            "--serial",
            "s",
            "--policy",
            "playground",
            "--",
            "tap 1 2",
        ]))
        .unwrap();
        assert_eq!(explicit.policy, Policy::Playground);
        assert_eq!(explicit.steps, vec!["tap 1 2"]);
    }
}

fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let guard = StopAll;
    match run(&opts, &guard) {
        Ok(()) => {
            drop(guard);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            drop(guard);
            ExitCode::from(1)
        }
    }
}
