//! `FakeAdb`: canned adb outputs keyed by an argument pattern, for tests on any
//! OS without devices. Rules are checked in the order they were added; a rule
//! replaces an earlier rule with the same pattern. An explicit transport state
//! (offline/missing/unauthorized) wins over canned command output.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::adb::{Adb, AdbRunner, AdbState};

/// One recorded adb invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCall {
    pub args: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
struct Rule {
    pattern: String,
    result: Result<Vec<u8>, String>,
}

/// A scripted `AdbRunner`. Build it with `on`/`on_error`, wrap in `Arc` and
/// pass to `Adb::with_runner` (or use [`FakeAdb::adb`]).
#[derive(Debug, Default)]
pub struct FakeAdb {
    rules: Mutex<Vec<Rule>>,
    calls: Mutex<Vec<FakeCall>>,
    state: Mutex<Option<AdbState>>,
}

impl FakeAdb {
    pub fn new() -> Self {
        FakeAdb::default()
    }

    /// Force `adb get-state` and every command to behave as `state`.
    pub fn set_state(&self, state: AdbState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
    }

    /// Reply with `output` whenever the joined arguments contain `pattern`.
    pub fn on(&self, pattern: &str, output: impl Into<Vec<u8>>) -> &Self {
        self.on_result(pattern, Ok(output.into()))
    }

    /// Reply with a UTF-8 string.
    pub fn on_str(&self, pattern: &str, output: &str) -> &Self {
        self.on(pattern, output.as_bytes().to_vec())
    }

    /// Fail with `error` whenever the joined arguments contain `pattern`.
    pub fn on_error(&self, pattern: &str, error: &str) -> &Self {
        self.on_result(pattern, Err(error.to_string()))
    }

    /// Fail with `error` whenever the joined arguments contain `pattern`.
    pub fn fail(&self, pattern: &str, error: &str) -> &Self {
        self.on_error(pattern, error)
    }

    /// Add or replace a rule with an explicit result.
    pub fn on_result(&self, pattern: &str, result: Result<Vec<u8>, String>) -> &Self {
        let mut rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        rules.retain(|r| r.pattern != pattern);
        rules.push(Rule { pattern: pattern.to_string(), result });
        self
    }

    /// All invocations so far, in order.
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|c| c.args.clone())
            .collect()
    }

    /// All invocations with their timeouts.
    pub fn calls_with_timeout(&self) -> Vec<FakeCall> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// An `Adb` handle backed by this fake.
    pub fn adb(self: &Arc<Self>, serial: &str) -> Adb {
        Adb::with_runner(serial, self.clone())
    }
}

impl AdbRunner for FakeAdb {
    fn run(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(FakeCall { args: args.to_vec(), timeout });
        let joined = args.join(" ");
        let forced = *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = forced {
            if joined.ends_with("get-state") {
                return match state {
                    AdbState::Device => Ok(b"device\n".to_vec()),
                    AdbState::Offline => Ok(b"offline\n".to_vec()),
                    AdbState::Unauthorized => Ok(b"unauthorized\n".to_vec()),
                    AdbState::Missing => Err("adb: no devices/emulators found".to_string()),
                };
            }
            if state != AdbState::Device {
                let serial = args.get(1).map(String::as_str).unwrap_or("?");
                return Err(match state {
                    AdbState::Offline => format!("adb: device {serial} offline"),
                    AdbState::Unauthorized => format!("adb: device {serial} unauthorized"),
                    AdbState::Missing | AdbState::Device => format!("adb: device {serial} not found"),
                });
            }
        }
        let rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        for rule in rules.iter() {
            if joined.contains(&rule.pattern) {
                return rule.result.clone();
            }
        }
        if joined.ends_with("get-state") {
            return Ok(b"device\n".to_vec());
        }
        Err(format!("fake adb: no canned output for `{joined}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_matching_rule_wins_and_calls_are_recorded() {
        let fake = FakeAdb::new();
        fake.on("get-state", "device").on("screencap", "png").on_error("boot_id", "nope");
        let r = fake.run(&["-s".into(), "s".into(), "shell".into(), "screencap".into()], Duration::from_secs(2));
        assert_eq!(r.unwrap(), b"png");
        let r = fake.run(&["-s".into(), "s".into(), "get-state".into()], Duration::from_secs(5));
        assert_eq!(r.unwrap(), b"device");
        let r = fake.run(&["-s".into(), "s".into(), "shell".into(), "boot_id".into()], Duration::from_secs(1));
        assert_eq!(r.unwrap_err(), "nope");
        let calls = fake.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(fake.calls_with_timeout()[0].timeout, Duration::from_secs(2));
        let missing = fake.run(&["-s".into(), "s".into(), "other".into()], Duration::from_secs(1));
        assert!(missing.unwrap_err().contains("no canned output"));
    }

    #[test]
    fn replacing_a_rule_and_forcing_offline_state() {
        let fake = FakeAdb::new();
        fake.on("screencap", "old").on("screencap", "new");
        let args = ["-s".to_string(), "s".into(), "exec-out".into(), "screencap -p".into()];
        assert_eq!(fake.run(&args, Duration::from_secs(1)).unwrap(), b"new");
        fake.set_state(AdbState::Offline);
        let e = fake.run(&args, Duration::from_secs(1)).unwrap_err();
        assert!(e.contains("offline"), "{e}");
        let get_state = ["-s".to_string(), "s".into(), "get-state".into()];
        assert_eq!(fake.run(&get_state, Duration::from_secs(1)).unwrap(), b"offline\n");
    }
}
