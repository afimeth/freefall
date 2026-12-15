//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//! freefall-linux --fleet [--machine NAME] [--token-file PATH] [--allow-remote-brain]
//!                [--no-requests] [--display N] [--interactive-approval]
//!                [--input-backend NAME] [--mode drive --drive-consent]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.
//!
//! `--fleet` joins the brain's fleet as one machine and keeps running
//! (reconnecting) until stopped; see [`crate::fleet`]. Drive mode stays refused
//! here except `--fleet --mode drive --drive-consent` on a machine whose
//! `~/.config/freefall/client.toml` (mode 0600) says
//! `[client] allow_headless_drive = true`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode, valid_machine};
use crate::session::{Client, ClientConfig, Launcher};
use crate::transport::{AUTH_REJECTED, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Join the brain's fleet as one machine (`crate::fleet`).
    pub fleet: bool,
    /// Fleet machine name; None = the host name, lowercased.
    pub machine: Option<String>,
    /// The fleet token (mode 0600); None = ~/.config/freefall/fleet-token.
    pub token_file: Option<PathBuf>,
    /// Allow a token-authenticated brain outside the tailnet ranges.
    pub allow_remote_brain: bool,
    /// May requests typed here go to other machines (`--no-requests` = false).
    pub requests: bool,
    /// The display to capture first (full screen).
    pub display: u32,
    /// Let portal consent dialogs show (off for unattended fleet clients).
    pub interactive_approval: bool,
    /// `--drive-consent`: with `--fleet --mode drive` and allow_headless_drive.
    pub drive_consent: bool,
    /// Drive-mode input backend name for the OS crate (e.g. "portal", "uinput").
    pub input_backend: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            brain: DEFAULT_BRAIN_URL.into(),
            text: None,
            mode: Mode::DryRun,
            private: None,
            fake: false,
            seconds: 30,
            fleet: false,
            machine: None,
            token_file: None,
            allow_remote_brain: false,
            requests: true,
            display: 1,
            interactive_approval: false,
            drive_consent: false,
            input_backend: None,
        }
    }
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--fleet" => a.fleet = true,
            "--machine" => {
                let m = value()?;
                if !valid_machine(&m) {
                    return Err("a machine name is 1-32 of a-z, 0-9 and -, starting with a letter or digit".into());
                }
                a.machine = Some(m);
            }
            "--token-file" => a.token_file = Some(PathBuf::from(value()?)),
            "--allow-remote-brain" => a.allow_remote_brain = true,
            "--no-requests" => a.requests = false,
            "--display" => {
                a.display = value()?.parse().map_err(|_| "display must be a number")?;
            }
            "--interactive-approval" => a.interactive_approval = true,
            "--drive-consent" => a.drive_consent = true,
            "--input-backend" => a.input_backend = Some(value()?),
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.mode == Mode::Drive && !(a.fleet && a.drive_consent) {
        return Err("drive mode needs the app's consent flow, which this headless client does not have \
                    (fleet test machines: --fleet --mode drive --drive-consent with allow_headless_drive)"
            .into());
    }
    if a.drive_consent && a.mode != Mode::Drive {
        return Err("--drive-consent goes with --mode drive".into());
    }
    if !a.fleet && (a.machine.is_some() || a.token_file.is_some() || a.allow_remote_brain || !a.requests) {
        return Err("--machine, --token-file, --allow-remote-brain and --no-requests need --fleet".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: [--fake] [--brain URL] [--text TEXT] [--mode dry-run|background] [--private NAME] \
[--seconds N] [--display N] [--fleet [--machine NAME] [--token-file PATH] [--allow-remote-brain] [--no-requests] \
[--interactive-approval] [--input-backend NAME] [--mode drive --drive-consent]]";

/// What the OS crate builds for a real (non-fake) run.
pub struct RealSetup {
    pub backends: Backends,
    /// The app instance `--private NAME` resolved to.
    pub binding: Option<TargetBinding>,
    /// (display id, output name), e.g. (1, "DP-1"), for the fleet roster.
    pub screen_names: Vec<(u32, String)>,
    /// Runs `open "App"` lines outside dry-run.
    pub launcher: Option<Launcher>,
}

impl RealSetup {
    /// The fake backends, bound to [`FAKE_TARGET`] for `--private`.
    pub fn fake(a: &Args) -> RealSetup {
        let binding = a.private.as_ref().map(|_| FAKE_TARGET);
        RealSetup { backends: fakes::backends(binding).0, binding, screen_names: vec![(1, "fake-1".into())], launcher: None }
    }
}

/// `~/.config/freefall/<name>` (`%APPDATA%\\freefall\\<name>` on Windows).
pub fn config_path(name: &str) -> Option<PathBuf> {
    if cfg!(windows) {
        return std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("freefall").join(name));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("freefall").join(name))
}

/// Refuse a secret file that group or others may read or write.
pub fn check_private(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!("{} must be private: chmod 600 it (it is {mode:o})", path.display()));
        }
    }
    Ok(())
}

/// The fleet token: one line of hex in a 0600 file. The value never goes in an error.
pub fn read_token(path: &Path) -> Result<String, String> {
    check_private(path)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    let token = text.trim();
    if token.len() < 32 || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{} does not hold a fleet token (hex from `freefall fleet token`)", path.display()));
    }
    Ok(token.to_string())
}

/// `[client] allow_headless_drive = true` in a private client.toml.
pub fn headless_drive_allowed(path: &Path) -> Result<(), String> {
    let why = format!("drive mode from the headless fleet client needs `[client] allow_headless_drive = true` in {} (mode 0600)", path.display());
    check_private(path).map_err(|e| format!("{why}: {e}"))?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{why}: {e}"))?;
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == '[' || c == ']').trim().to_string();
        } else if section == "client"
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "allow_headless_drive"
        {
            return if v.trim() == "true" { Ok(()) } else { Err(why) };
        }
    }
    Err(why)
}

/// The host name, lowercased, if it is a valid machine name.
pub fn default_machine() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())?;
    let m = raw.trim().split('.').next().unwrap_or("").to_lowercase();
    valid_machine(&m).then_some(m)
}

/// Exit code for a token the brain rejected (no retry).
pub const EXIT_AUTH: i32 = 3;

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };

/// The binary entry with a full real setup (Linux): `--fleet`, `--private`
/// bound to the real target, screen names and the `open` launcher.
pub fn main_with(client_name: &str, real: fn(&Args) -> Result<RealSetup, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if a.mode == Mode::Drive {
        let allowed = config_path("client.toml").ok_or("no config directory".to_string()).and_then(|p| headless_drive_allowed(&p));
        if let Err(e) = allowed {
            eprintln!("{e}");
            return 2;
        }
    }
    let setup = if a.fake {
        RealSetup::fake(&a)
    } else {
        match real(&a) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    if a.private.is_some() && setup.binding.is_none() {
        eprintln!("--private: the app was not found");
        return 2;
    }
    if a.fleet {
        return match crate::fleet::run_fleet(client_name, &a, setup) {
            Ok(()) => 0,
            Err(e) if e.starts_with(AUTH_REJECTED) => {
                eprintln!("error: {e}");
                EXIT_AUTH
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    match run_with(client_name, &a, setup) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if a.fleet || a.mode == Mode::Drive {
        eprintln!("fleet mode is not available in this client yet");
        return 2;
    }
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    match run(client_name, &a, backends) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// The session config the runner and the fleet loop share.
pub fn client_config(client_name: &str, a: &Args, binding: Option<TargetBinding>, launcher: Option<Launcher>) -> ClientConfig {
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.drive_consent = a.mode == Mode::Drive && a.drive_consent;
    cfg.scope = match (&a.private, binding) {
        (Some(name), Some(binding)) => CaptureScope::Private { display: a.display, binding, name: name.clone() },
        _ => CaptureScope::FullScreen { display: a.display },
    };
    cfg.launcher = launcher;
    cfg
}

/// Connect, send one request, answer the brain until the task ends or time is up.
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    let binding = a.private.as_ref().map(|_| FAKE_TARGET);
    run_with(client_name, a, RealSetup { backends, binding, screen_names: Vec::new(), launcher: None })
}

/// [`run`] with a real setup: `--private` binds to `setup.binding`.
pub fn run_with(client_name: &str, a: &Args, setup: RealSetup) -> Result<Vec<String>, String> {
    let cfg = client_config(client_name, a, setup.binding, setup.launcher);
    let backends = setup.backends;
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    let created = c.start(Duration::from_secs(5))?;
    let mut out = vec![format!("session {} with {}", created.session, created.brain)];
    c.capture_once()?;
    if let Some(text) = &a.text {
        c.send_text(text)?;
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let mut last_frame = Instant::now();
    let mut ended = a.text.is_none();
    while Instant::now() < deadline && !ended {
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(200))?
            && matches!(t.state.as_str(), "done" | "stopped")
        {
            ended = true;
        }
        if last_frame.elapsed() >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = Instant::now();
        }
    }
    for r in &c.results {
        out.push(format!("{} ok={} {}", r.cmd_id, r.ok, r.error.clone().unwrap_or_default()));
    }
    out.extend(c.said.iter().map(|s| format!("say: {s}")));
    if !ended {
        out.push("timed out before the task ended".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn fleet_flags() {
        let a = parse_args(&s(&["--fleet", "--machine", "monster", "--token-file", "/t", "--allow-remote-brain",
                                 "--no-requests", "--display", "2", "--interactive-approval", "--input-backend", "uinput"]))
            .unwrap();
        assert!(a.fleet && a.allow_remote_brain && !a.requests && a.interactive_approval);
        assert_eq!((a.machine.as_deref(), a.display, a.input_backend.as_deref()), (Some("monster"), 2, Some("uinput")));
        assert_eq!(a.token_file, Some(PathBuf::from("/t")));
        assert!(parse_args(&s(&["--fleet", "--machine", "Monster"])).is_err());
        assert!(parse_args(&s(&["--machine", "monster"])).is_err(), "fleet flags need --fleet");
        assert!(parse_args(&s(&["--no-requests"])).is_err());
        // Drive: only --fleet --mode drive --drive-consent passes parsing (client.toml is checked at start).
        assert!(parse_args(&s(&["--fleet", "--mode", "drive"])).is_err());
        assert!(parse_args(&s(&["--mode", "drive", "--drive-consent"])).is_err());
        assert!(parse_args(&s(&["--drive-consent"])).is_err());
        let d = parse_args(&s(&["--fleet", "--mode", "drive", "--drive-consent"])).unwrap();
        assert!(d.drive_consent && d.mode == Mode::Drive);
        let cfg = client_config("t/0", &d, None, None);
        assert!(cfg.drive_consent && cfg.fleet.is_none() && cfg.launcher.is_none());
    }

    fn private_file(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = mode;
        p
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("freefall-runner-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn token_file_must_be_private_and_hex() {
        let d = scratch("token");
        let token = "ab".repeat(32);
        let ok = private_file(&d, "ok", &format!("{token}\n"), 0o600);
        assert_eq!(read_token(&ok).unwrap(), token);
        let bad = private_file(&d, "junk", "not a token", 0o600);
        let e = read_token(&bad).unwrap_err();
        assert!(!e.contains("not a token"));
        #[cfg(unix)]
        {
            let open = private_file(&d, "open", &token, 0o644);
            let e = read_token(&open).unwrap_err();
            assert!(e.contains("chmod 600") && !e.contains(&token), "{e}");
            let group = private_file(&d, "group", &token, 0o640);
            assert!(read_token(&group).is_err());
        }
        assert!(read_token(&d.join("missing")).is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn headless_drive_needs_the_client_toml_switch() {
        let d = scratch("drive");
        let yes = private_file(&d, "yes.toml", "# test machine\n[client]\nallow_headless_drive = true # monster only\n", 0o600);
        assert!(headless_drive_allowed(&yes).is_ok());
        let no = private_file(&d, "no.toml", "[client]\nallow_headless_drive = false\n", 0o600);
        assert!(headless_drive_allowed(&no).is_err());
        let other = private_file(&d, "other.toml", "[other]\nallow_headless_drive = true\n", 0o600);
        assert!(headless_drive_allowed(&other).is_err());
        #[cfg(unix)]
        {
            let open = private_file(&d, "open.toml", "[client]\nallow_headless_drive = true\n", 0o644);
            assert!(headless_drive_allowed(&open).is_err());
        }
        assert!(headless_drive_allowed(&d.join("missing.toml")).is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!((a.mode, a.fake, a.brain.as_str()), (Mode::DryRun, true, DEFAULT_BRAIN_URL));
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(parse_args(&s(&["--mode", "background", "--private", "FixtureApp"])).unwrap().private.as_deref(), Some("FixtureApp"));
    }
}
