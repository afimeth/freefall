//! The adb seam: one runner trait, a real process runner with timeouts, and
//! the handful of adb commands the Android client needs.
//!
//! Every command has a timeout. A hung `adb` is killed and reported as a
//! timeout; it is never left behind. The adb server on the host is shared with
//! other tools, so this module never runs `adb kill-server` and never
//! disconnects a serial it does not own.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Prefix of errors caused by an unreachable device (offline, gone,
/// unauthorized). Capture turns these into `capture_stale` / `capture_ended`.
pub const ADB_OFFLINE: &str = "adb_offline";

/// Prefix of errors where the runner's own timeout killed a slow adb command.
/// This is not a transport/offline marker: a slow device can still be online.
pub const ADB_TIMEOUT: &str = "adb_timeout";

/// How an adb command is executed. Tests use `testing::FakeAdb`.
pub trait AdbRunner: Send + Sync {
    fn run(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String>;
}

/// Runs the real adb binary and kills it when `timeout` expires.
pub struct RealRunner {
    bin: PathBuf,
}

impl RealRunner {
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        RealRunner { bin: bin.into() }
    }
}

#[cfg(unix)]
fn kill_child_tree(child: &mut Child) {
    // The child is its own process-group leader (process_group(0)), so killing
    // the negative pid also kills grandchildren that still hold our pipes.
    let pid = child.id() as i32;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_child_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl AdbRunner for RealRunner {
    fn run(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", self.bin.display()))?;
        let mut stdout = child.stdout.take().ok_or("adb: no stdout pipe")?;
        let mut stderr = child.stderr.take().ok_or("adb: no stderr pipe")?;
        // Read both pipes while waiting: screencap output is many megabytes and
        // would block the child if we waited before reading it.
        let out_thread = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stdout.read_to_end(&mut v);
            v
        });
        let err_thread = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stderr.read_to_end(&mut v);
            v
        });
        let started = Instant::now();
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        kill_child_tree(&mut child);
                        timed_out = true;
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    kill_child_tree(&mut child);
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(format!("adb wait failed: {e}"));
                }
            }
        };
        let out = out_thread.join().unwrap_or_default();
        let err = err_thread.join().unwrap_or_default();
        if timed_out {
            return Err(format!(
                "{ADB_TIMEOUT}: {} timed out after {:.1}s",
                self.bin.display(),
                timeout.as_secs_f64()
            ));
        }
        match status {
            Some(status) if status.success() => Ok(out),
            Some(status) => {
                let message = String::from_utf8_lossy(&err);
                let message = message.trim();
                if message.is_empty() {
                    Err(format!("{} exited with {status}", self.bin.display()))
                } else {
                    Err(message.to_string())
                }
            }
            None => Err("adb did not exit".into()),
        }
    }
}

/// Quote one argument for the device's `sh` with single quotes, escaping any
/// embedded single quote as `'\''`.
pub fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// `adb get-state` for one serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdbState {
    Device,
    Offline,
    Unauthorized,
    Missing,
}

/// One adb serial, plus the runner used to talk to it.
#[derive(Clone)]
pub struct Adb {
    bin: Option<PathBuf>,
    serial: String,
    runner: Arc<dyn AdbRunner>,
}

impl std::fmt::Debug for Adb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adb")
            .field("bin", &self.bin)
            .field("serial", &self.serial)
            .finish_non_exhaustive()
    }
}

impl Adb {
    /// The real adb binary.
    pub fn new(bin: &Path, serial: &str) -> Adb {
        Adb {
            bin: Some(bin.to_path_buf()),
            serial: serial.to_string(),
            runner: Arc::new(RealRunner::new(bin)),
        }
    }

    /// A runner supplied by a test (`testing::FakeAdb`). `spawn_shell` needs a
    /// real binary and is unavailable on a mock runner.
    pub fn with_runner(serial: &str, r: Arc<dyn AdbRunner>) -> Adb {
        Adb { bin: None, serial: serial.to_string(), runner: r }
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    fn args(&self, rest: &[&str]) -> Vec<String> {
        let mut v = Vec::with_capacity(rest.len() + 2);
        v.push("-s".into());
        v.push(self.serial.clone());
        v.extend(rest.iter().map(|s| (*s).to_string()));
        v
    }

    fn call(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String> {
        self.runner.run(args, timeout)
    }

    fn device(&self, rest: &[&str], timeout: Duration) -> Result<Vec<u8>, String> {
        self.call(&self.args(rest), timeout)
    }

    /// `adb get-state`. A failure is classified from its message.
    pub fn state(&self) -> AdbState {
        let args = self.args(&["get-state"]);
        match self.call(&args, Duration::from_secs(5)) {
            Ok(out) => classify_state(&String::from_utf8_lossy(&out)),
            Err(e) => classify_state_error(&e),
        }
    }

    /// `adb connect SERIAL` (host:port serials). Already connected is success.
    pub fn connect(&self) -> Result<(), String> {
        let args = vec!["connect".to_string(), self.serial.clone()];
        let out = self.call(&args, Duration::from_secs(10))?;
        let text = String::from_utf8_lossy(&out);
        let lower = text.to_ascii_lowercase();
        if ["failed", "cannot", "unable", "refused", "timed out", "no route"]
            .iter()
            .any(|m| lower.contains(m))
        {
            return Err(format!("adb connect {}: {}", self.serial, text.trim()));
        }
        Ok(())
    }

    /// `adb disconnect SERIAL` for this handle's own serial only. A TCP
    /// transport stuck in `offline` needs this before `connect` can recover it.
    pub fn disconnect(&self) -> Result<(), String> {
        let args = vec!["disconnect".to_string(), self.serial.clone()];
        let out = self.call(&args, Duration::from_secs(10))?;
        let text = String::from_utf8_lossy(&out);
        let lower = text.to_ascii_lowercase();
        if ["failed", "cannot", "unable", "refused", "timed out", "no route"]
            .iter()
            .any(|m| lower.contains(m))
        {
            return Err(format!("adb disconnect {}: {}", self.serial, text.trim()));
        }
        Ok(())
    }

    /// Run a shell command; its stdout as a trimmed string.
    pub fn shell(&self, cmd: &str, timeout: Duration) -> Result<String, String> {
        let out = self.device(&["shell", cmd], timeout).map_err(offline_error)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Run an exec-out command; raw stdout bytes (no pty mangling).
    pub fn exec_out(&self, cmd: &str, timeout: Duration) -> Result<Vec<u8>, String> {
        self.device(&["exec-out", cmd], timeout).map_err(offline_error)
    }

    pub fn push(&self, local: &Path, remote: &str) -> Result<(), String> {
        let local = local.to_string_lossy().to_string();
        self.device(&["push", &local, remote], Duration::from_secs(30))
            .map(|_| ())
            .map_err(offline_error)
    }

    pub fn forward(&self, port: u16, remote: &str) -> Result<(), String> {
        let tcp = format!("tcp:{port}");
        self.device(&["forward", &tcp, remote], Duration::from_secs(5))
            .map(|_| ())
            .map_err(offline_error)
    }

    pub fn forward_remove(&self, port: u16) -> Result<(), String> {
        let tcp = format!("tcp:{port}");
        self.device(&["forward", "--remove", &tcp], Duration::from_secs(5))
            .map(|_| ())
            .map_err(offline_error)
    }

    /// Start a long-lived `adb shell` child (scrcpy-server). Needs a real adb
    /// binary; a mock runner cannot spawn processes.
    pub fn spawn_shell(&self, cmd: &str) -> Result<Child, String> {
        let bin = self.bin.as_ref().ok_or("adb: spawn_shell needs a real adb binary")?;
        Command::new(bin)
            .args(["-s", &self.serial, "shell", cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", bin.display()))
    }

    /// The front window as `"package/activity"`, from `dumpsys window`.
    pub fn focus(&self) -> Result<Option<String>, String> {
        self.focus_with_window().map(|(focus, _)| focus)
    }

    /// The front window and the raw `dumpsys window` output it was parsed
    /// from, so callers can also reject notification-shade/RemoteInput focus.
    pub fn focus_with_window(&self) -> Result<(Option<String>, String), String> {
        let text = self.shell("dumpsys window", Duration::from_secs(5))?;
        let focus = parse_focus(&text);
        Ok((focus, text))
    }

    /// The kernel boot id: the stand-in binding's start time.
    pub fn boot_id(&self) -> Result<String, String> {
        let id = self.shell("cat /proc/sys/kernel/random/boot_id", Duration::from_secs(5))?;
        if id.is_empty() {
            Err(format!("{ADB_OFFLINE}: empty boot id from {}", self.serial))
        } else {
            Ok(id)
        }
    }
}

fn offline_marker(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "offline",
        "device not found",
        "no devices",
        "no emulators",
        "cannot connect",
        "failed to connect",
        "connection reset",
        "connection refused",
        "protocol fault",
        "device unauthorized",
        "unauthorized",
    ]
    .iter()
    .any(|m| lower.contains(m))
        || (lower.contains("device") && lower.contains("not found"))
}

fn offline_error(e: String) -> String {
    if e.starts_with(ADB_OFFLINE) {
        e
    } else if offline_marker(&e) {
        format!("{ADB_OFFLINE}: {e}")
    } else {
        e
    }
}

fn classify_state(out: &str) -> AdbState {
    match out.trim() {
        "device" => AdbState::Device,
        "offline" => AdbState::Offline,
        "unauthorized" => AdbState::Unauthorized,
        other if other.contains("offline") => AdbState::Offline,
        other if other.contains("unauthorized") => AdbState::Unauthorized,
        _ => AdbState::Missing,
    }
}

fn classify_state_error(err: &str) -> AdbState {
    let lower = err.to_ascii_lowercase();
    if lower.contains("unauthorized") {
        AdbState::Unauthorized
    } else if lower.contains("offline")
        || lower.contains("cannot connect")
        || lower.contains("failed to connect")
        || lower.contains("connection")
    {
        AdbState::Offline
    } else {
        AdbState::Missing
    }
}

fn focus_component(rest: &str) -> Option<String> {
    for token in rest.split_whitespace() {
        let token = token.trim_matches(|c: char| matches!(c, '}' | ')' | ',' | ';'));
        let Some((pkg, activity)) = token.split_once('/') else { continue };
        if pkg.is_empty() || pkg.contains('=') || pkg.contains('{') || activity.is_empty() {
            continue;
        }
        return Some(format!("{pkg}/{activity}"));
    }
    None
}

fn line_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| line.split_once(key).map(|(_, rest)| rest))
}

/// Pick the current focused app as `package/activity`. A present
/// `mCurrentFocus` that is a non-app window (NotificationShade, StatusBar,
/// RemoteInput, `null`, ...) yields None instead of falling through to the
/// app underneath it in `mFocusedApp`. Only when `mCurrentFocus` is absent do
/// `mFocusedApp` and `mResumedActivity` supply the component.
pub fn parse_focus(text: &str) -> Option<String> {
    if let Some(rest) = line_after(text, "mCurrentFocus=") {
        return focus_component(rest);
    }
    if let Some(rest) = line_after(text, "mFocusedApp=")
        && let Some(component) = focus_component(rest)
    {
        return Some(component);
    }
    for key in ["mResumedActivity:", "mResumedActivity="] {
        if let Some(rest) = line_after(text, key)
            && let Some(component) = focus_component(rest)
        {
            return Some(component);
        }
    }
    None
}

/// True when `dumpsys window` says the notification shade or a RemoteInput
/// window currently has input focus. Refuse Enter/Text there even if an app
/// is listed underneath in `mFocusedApp`.
pub fn shade_or_remote_input_focused(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        let is_focus_line = trimmed.starts_with("mCurrentFocus=")
            || trimmed.starts_with("mFocusedWindow=")
            || trimmed.contains(" mCurrentFocus=")
            || trimmed.contains(" mFocusedWindow=");
        if !is_focus_line {
            return false;
        }
        ["NotificationShade", "RemoteInput", "StatusBar", "com.android.systemui"]
            .iter()
            .any(|needle| trimmed.contains(needle))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_parsers_cover_android_10_11_and_14() {
        let a10 = "  mCurrentFocus=Window{3a1b2c3 u0 com.android.launcher3/com.android.launcher3.Launcher}";
        assert_eq!(parse_focus(a10).as_deref(), Some("com.android.launcher3/com.android.launcher3.Launcher"));
        let a11 = "  mCurrentFocus=Window{1 u0 com.android.settings/com.android.settings.Settings}";
        assert_eq!(parse_focus(a11).as_deref(), Some("com.android.settings/com.android.settings.Settings"));
        let a14 = "  mCurrentFocus=Window{9 u0 com.android.deskclock/com.android.deskclock.DeskClock}";
        assert_eq!(parse_focus(a14).as_deref(), Some("com.android.deskclock/com.android.deskclock.DeskClock"));
        assert_eq!(parse_focus("  mCurrentFocus=Window{9 u0 NotificationShade}"), None);
        assert_eq!(parse_focus("  mCurrentFocus=null"), None);
        let shade_with_app = "  mCurrentFocus=Window{9 u0 NotificationShade}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n";
        assert_eq!(parse_focus(shade_with_app), None);
        assert!(shade_or_remote_input_focused(shade_with_app));
        let remote = "  mCurrentFocus=Window{9 u0 RemoteInput}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n";
        assert_eq!(parse_focus(remote), None);
        assert!(shade_or_remote_input_focused(remote));
        assert!(!shade_or_remote_input_focused(a11));
        let fallback = "  mFocusedApp=ActivityRecord{2 u0 com.android.chrome/org.chromium.chrome.browser.ChromeTabbedActivity t7}";
        assert_eq!(
            parse_focus(fallback).as_deref(),
            Some("com.android.chrome/org.chromium.chrome.browser.ChromeTabbedActivity")
        );
        let resumed = "  mResumedActivity: ActivityRecord{3 u0 com.coloros.note/.NoteActivity t8}";
        assert_eq!(parse_focus(resumed).as_deref(), Some("com.coloros.note/.NoteActivity"));
    }

    #[test]
    fn state_reads_stdout_and_classifies_errors() {
        use crate::testing::FakeAdb;
        use std::sync::Arc;

        let fake = Arc::new(FakeAdb::new());
        fake.on("get-state", "device\n");
        assert_eq!(fake.adb("s").state(), AdbState::Device);
        let fake = Arc::new(FakeAdb::new());
        fake.on("get-state", "offline\n");
        assert_eq!(fake.adb("s").state(), AdbState::Offline);
        let fake = Arc::new(FakeAdb::new());
        fake.on("get-state", "unauthorized\n");
        assert_eq!(fake.adb("s").state(), AdbState::Unauthorized);
        let fake = Arc::new(FakeAdb::new());
        fake.on_error("get-state", "error: device 's' not found");
        assert_eq!(fake.adb("s").state(), AdbState::Missing);
        let fake = Arc::new(FakeAdb::new());
        fake.on_error("get-state", "adb: device offline");
        assert_eq!(fake.adb("s").state(), AdbState::Offline);
    }

    #[test]
    fn shell_and_exec_out_use_the_serial_and_mark_offline_errors() {
        use crate::testing::FakeAdb;
        use std::sync::Arc;

        let fake = Arc::new(FakeAdb::new());
        fake.on("shell cat /proc/sys/kernel/random/boot_id", "boot-1\n")
            .on("exec-out screencap -p", vec![0x89, b'P', b'N', b'G']);
        let adb = fake.adb("100.68.242.35:5555");
        assert_eq!(adb.boot_id().unwrap(), "boot-1");
        assert_eq!(adb.exec_out("screencap -p", Duration::from_secs(1)).unwrap(), vec![0x89, b'P', b'N', b'G']);
        assert_eq!(fake.calls()[0][..3], ["-s", "100.68.242.35:5555", "shell"]);

        let fake = Arc::new(FakeAdb::new());
        fake.on_error("shell wm size", "error: device offline");
        let e = fake.adb("s").shell("wm size", Duration::from_secs(1)).unwrap_err();
        assert!(e.starts_with(ADB_OFFLINE), "{e}");

        let fake = Arc::new(FakeAdb::new());
        fake.on_error("shell uiautomator dump", "adb_timeout: /usr/bin/adb timed out after 10.0s");
        let e = fake.adb("s").shell("uiautomator dump", Duration::from_secs(10)).unwrap_err();
        assert!(e.starts_with(ADB_TIMEOUT), "{e}");
        assert!(!e.starts_with(ADB_OFFLINE), "{e}");
    }

    #[test]
    fn disconnect_targets_only_this_handles_serial() {
        use crate::testing::FakeAdb;
        use std::sync::Arc;

        let fake = Arc::new(FakeAdb::new());
        fake.on("disconnect 10.0.0.2:5555", "disconnected 10.0.0.2:5555\n");
        let adb = fake.adb("10.0.0.2:5555");
        assert!(adb.disconnect().is_ok());
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], ["disconnect", "10.0.0.2:5555"]);
    }

    #[test]
    fn offline_markers_are_real_adb_transport_errors_only() {
        assert!(offline_marker("error: device offline"));
        assert!(offline_marker("error: device 's' not found"));
        assert!(offline_marker("adb: device unauthorized"));
        assert!(offline_marker("adb: failed to connect to 'x'"));
        assert!(!offline_marker("/usr/bin/adb timed out after 10.0s"));
        assert!(!offline_marker("adb_timeout: /usr/bin/adb timed out after 10.0s"));
        assert!(!offline_marker("uiautomator dump closed"));
    }

    #[test]
    fn sh_quote_wraps_in_single_quotes_and_escapes_embedded_quotes() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
        assert_eq!(sh_quote("$HOME; `id` & \"x\""), "'$HOME; `id` & \"x\"'");
    }

    #[cfg(unix)]
    #[test]
    fn the_real_runner_times_out_and_kills_the_child() {
        let runner = RealRunner::new("/bin/sh");
        let started = Instant::now();
        let e = runner.run(&["-c".into(), "sleep 5".into()], Duration::from_millis(60)).unwrap_err();
        assert!(e.starts_with(ADB_TIMEOUT), "{e}");
        assert!(e.contains("timed out"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let out = runner.run(&["-c".into(), "printf hi".into()], Duration::from_secs(2)).unwrap();
        assert_eq!(out, b"hi");
    }

    #[cfg(unix)]
    #[test]
    fn the_real_runner_kills_grandchildren_holding_the_pipes_on_timeout() {
        let runner = RealRunner::new("/bin/sh");
        let started = Instant::now();
        let e = runner
            .run(&["-c".into(), "sleep 5; true".into()], Duration::from_millis(60))
            .unwrap_err();
        assert!(e.starts_with(ADB_TIMEOUT), "{e}");
        assert!(e.contains("timed out"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2), "reader threads blocked on grandchild");
    }
}
