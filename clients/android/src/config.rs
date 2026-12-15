//! `~/.config/freefall/android.toml`: a deliberately small TOML subset parsed
//! by hand (like `client.toml`), with validation and per-device settings.
//!
//! Supported syntax: `[section]`, `[device.NAME]`, `key = "string"`,
//! `key = true|false`, `key = 123`, `key = ["a", "b"]` and `#` comments.
//! Anything else is an error that names the line.
//!
//! The file must be private (mode 0600) and is checked with
//! `runner::check_private` like the fleet token.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode, valid_machine};
use freefall_client_core::runner;

/// A device's input policy: the real limit on what a device may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Playground,
    Harmless,
    NavOnly,
    Observe,
}

impl Policy {
    pub fn parse(s: &str) -> Option<Policy> {
        match s {
            "playground" => Some(Policy::Playground),
            "harmless" => Some(Policy::Harmless),
            "nav-only" => Some(Policy::NavOnly),
            "observe" => Some(Policy::Observe),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Policy::Playground => "playground",
            Policy::Harmless => "harmless",
            Policy::NavOnly => "nav-only",
            Policy::Observe => "observe",
        }
    }
}

impl std::fmt::Display for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `[android]` section: shared settings for the one process.
#[derive(Debug, Clone, PartialEq)]
pub struct AndroidConfig {
    pub brain: String,
    pub adb: PathBuf,
    pub scrcpy_server: PathBuf,
    pub scrcpy_version: String,
    /// JPEG long edge, as on Linux.
    pub max_edge: u32,
    pub jpeg_quality: u8,
    /// adb offline this long ends the capture (the machine leaves the roster).
    pub gone_after_s: u64,
}

impl Default for AndroidConfig {
    fn default() -> Self {
        AndroidConfig {
            brain: DEFAULT_BRAIN_URL.to_string(),
            adb: PathBuf::from("/usr/bin/adb"),
            scrcpy_server: PathBuf::from("/usr/share/scrcpy/scrcpy-server"),
            scrcpy_version: "5.1".to_string(),
            max_edge: 1568,
            jpeg_quality: 80,
            gone_after_s: 60,
        }
    }
}

/// One `[device.NAME]` section. `Device.name` holds the section key.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceConfig {
    pub serial: String,
    /// Roster screen name, e.g. "phone" -> "oppo:phone".
    pub screen: String,
    pub mode: Mode,
    pub policy: Policy,
    pub token_file: PathBuf,
    pub reconnect_hook: String,
    pub compose_guard_px: i32,
    pub extra_compose_packages: Vec<String>,
    pub extra_deny_labels: Vec<String>,
    pub open_allow: Vec<String>,
    pub enabled: bool,
    /// Copied from `[android]` when the config is loaded so the per-device
    /// backends (capture, scrcpy) see the shared settings on `dev.cfg`.
    pub max_edge: u32,
    pub jpeg_quality: u8,
    pub gone_after_s: u64,
    pub scrcpy_server: PathBuf,
    pub scrcpy_version: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        DeviceConfig {
            serial: String::new(),
            screen: String::new(),
            mode: Mode::DryRun,
            policy: Policy::Observe,
            token_file: PathBuf::new(),
            reconnect_hook: String::new(),
            compose_guard_px: 300,
            extra_compose_packages: Vec::new(),
            extra_deny_labels: Vec::new(),
            open_allow: Vec::new(),
            enabled: true,
            max_edge: 1568,
            jpeg_quality: 80,
            gone_after_s: 60,
            scrcpy_server: PathBuf::from("/usr/share/scrcpy/scrcpy-server"),
            scrcpy_version: "5.1".to_string(),
        }
    }
}

/// The parsed `android.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub android: AndroidConfig,
    pub devices: BTreeMap<String, DeviceConfig>,
}

impl Config {
    /// Load and validate a private config file.
    pub fn load(path: &Path) -> Result<Config, String> {
        runner::check_private(path).map_err(|e| format!("android config: {e}"))?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Parse and validate the file text.
    pub fn parse(text: &str) -> Result<Config, String> {
        Parser::new().run(text)
    }

    /// Enabled devices in config order (name-sorted because the map is ordered).
    pub fn enabled_devices(&self) -> Vec<(&str, &DeviceConfig)> {
        self.devices
            .iter()
            .filter(|(_, d)| d.enabled)
            .map(|(n, d)| (n.as_str(), d))
            .collect()
    }

    /// Apply `--only NAME[,NAME]`; None selects every enabled device.
    pub fn select<'a>(&'a self, only: Option<&[String]>) -> Result<Vec<(&'a str, &'a DeviceConfig)>, String> {
        match only {
            None => {
                let all = self.enabled_devices();
                if all.is_empty() {
                    return Err("no enabled devices in config".into());
                }
                Ok(all)
            }
            Some(names) => {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for name in names {
                    if !seen.insert(name.as_str()) {
                        continue;
                    }
                    let Some((key, cfg)) = self.devices.get_key_value(name) else {
                        return Err(format!("--only {name}: no such device in config"));
                    };
                    if !cfg.enabled {
                        return Err(format!("--only {name}: disabled in config"));
                    }
                    out.push((key.as_str(), cfg));
                }
                if out.is_empty() {
                    return Err("--only needs at least one device name".into());
                }
                Ok(out)
            }
        }
    }
}

/// Expand a leading `~` / `~/` with `$HOME`.
pub fn expand_path(raw: &str) -> PathBuf {
    expand_path_with(raw, std::env::var_os("HOME"))
}

pub fn expand_path_with(raw: &str, home: Option<std::ffi::OsString>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(h) = home
    {
        return PathBuf::from(h).join(rest);
    }
    PathBuf::from(raw)
}

pub fn default_token_file(name: &str) -> PathBuf {
    runner::config_path(&format!("fleet-token-{name}"))
        .unwrap_or_else(|| expand_path(&format!("~/.config/freefall/fleet-token-{name}")))
}

fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in line.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if b == b'#' {
            return &line[..i];
        }
    }
    line
}

fn parse_quoted(s: &str, n: usize) -> Result<(String, String), String> {
    let s = s.trim_start();
    if !s.starts_with('"') {
        return Err(format!("line {n}: expected a quoted string"));
    }
    let mut out = String::new();
    let mut chars = s[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                let Some((_, e)) = chars.next() else {
                    return Err(format!("line {n}: unterminated string escape"));
                };
                match e {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => return Err(format!("line {n}: unsupported string escape \\{other}")),
                }
            }
            '"' => {
                let consumed = 1 + i + 1;
                return Ok((out, s[consumed..].to_string()));
            }
            other => out.push(other),
        }
    }
    Err(format!("line {n}: unterminated string"))
}

fn parse_string(s: &str, n: usize) -> Result<String, String> {
    let (out, rest) = parse_quoted(s, n)?;
    if !rest.trim().is_empty() {
        return Err(format!("line {n}: unexpected text after string"));
    }
    Ok(out)
}

fn parse_bool(s: &str, n: usize) -> Result<bool, String> {
    match s.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("line {n}: expected true or false")),
    }
}

fn parse_u64(s: &str, n: usize) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("line {n}: expected a non-negative integer"));
    }
    s.parse().map_err(|_| format!("line {n}: integer out of range"))
}

fn parse_array(s: &str, n: usize) -> Result<Vec<String>, String> {
    let s = s.trim();
    let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
        return Err(format!("line {n}: expected an array of strings"));
    };
    let mut out = Vec::new();
    let mut rest = inner.trim().to_string();
    while !rest.is_empty() {
        let (value, after) = parse_quoted(&rest, n)?;
        out.push(value);
        let next = after.trim_start();
        if let Some(after_comma) = next.strip_prefix(',') {
            rest = after_comma.trim_start().to_string();
        } else if next.is_empty() {
            break;
        } else {
            return Err(format!("line {n}: expected ',' or ']' in array"));
        }
    }
    Ok(out)
}

struct DeviceBuilder {
    cfg: DeviceConfig,
    token_file: Option<PathBuf>,
    serial_set: bool,
    screen_set: bool,
}

impl DeviceBuilder {
    fn new() -> Self {
        DeviceBuilder {
            cfg: DeviceConfig::default(),
            token_file: None,
            serial_set: false,
            screen_set: false,
        }
    }
}

enum Section {
    None,
    Android,
    Device(String),
}

struct Parser {
    android: AndroidConfig,
    devices: BTreeMap<String, DeviceBuilder>,
    seen_sections: HashSet<String>,
}

impl Parser {
    fn new() -> Self {
        Parser {
            android: AndroidConfig::default(),
            devices: BTreeMap::new(),
            seen_sections: HashSet::new(),
        }
    }

    fn run(mut self, text: &str) -> Result<Config, String> {
        let mut section = Section::None;
        let mut keys: HashSet<String> = HashSet::new();
        for (idx, raw) in text.lines().enumerate() {
            let n = idx + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                if !line.ends_with(']') || line.len() < 2 {
                    return Err(format!("line {n}: malformed section header"));
                }
                let name = line[1..line.len() - 1].trim();
                if name == "android" {
                    if !self.seen_sections.insert("android".into()) {
                        return Err(format!("line {n}: duplicate [android] section"));
                    }
                    section = Section::Android;
                } else if let Some(dev) = name.strip_prefix("device.") {
                    let dev = dev.trim();
                    if !valid_machine(dev) {
                        return Err(format!(
                            "line {n}: invalid device name `{dev}`: use 1-32 of a-z, 0-9 and -, starting with a letter or digit"
                        ));
                    }
                    let full = format!("device.{dev}");
                    if !self.seen_sections.insert(full) {
                        return Err(format!("line {n}: duplicate [device.{dev}] section"));
                    }
                    if self.devices.insert(dev.to_string(), DeviceBuilder::new()).is_some() {
                        return Err(format!("line {n}: duplicate [device.{dev}] section"));
                    }
                    section = Section::Device(dev.to_string());
                } else {
                    return Err(format!("line {n}: unknown section [{name}]"));
                }
                keys.clear();
                continue;
            }
            let Some((key_raw, value_raw)) = line.split_once('=') else {
                return Err(format!("line {n}: expected key = value"));
            };
            let key = key_raw.trim();
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err(format!("line {n}: invalid key `{key}`"));
            }
            let value = value_raw.trim();
            if value.is_empty() {
                return Err(format!("line {n}: missing value for `{key}`"));
            }
            if !keys.insert(key.to_string()) {
                return Err(format!("line {n}: duplicate key `{key}` in this section"));
            }
            match &section {
                Section::None => return Err(format!("line {n}: key `{key}` is outside a section")),
                Section::Android => self.android_key(key, value, n)?,
                Section::Device(name) => {
                    let name = name.clone();
                    let dev = self.devices.get_mut(&name).expect("current device exists");
                    device_key(dev, key, value, n)?;
                }
            }
        }
        self.finish()
    }

    fn android_key(&mut self, key: &str, value: &str, n: usize) -> Result<(), String> {
        match key {
            "brain" => {
                let s = parse_string(value, n)?;
                if s.trim().is_empty() {
                    return Err(format!("line {n}: brain must not be empty"));
                }
                self.android.brain = s;
            }
            "adb" => {
                let s = parse_string(value, n)?;
                if s.trim().is_empty() {
                    return Err(format!("line {n}: adb path must not be empty"));
                }
                self.android.adb = expand_path(&s);
            }
            "scrcpy_server" => {
                let s = parse_string(value, n)?;
                if s.trim().is_empty() {
                    return Err(format!("line {n}: scrcpy_server must not be empty"));
                }
                self.android.scrcpy_server = expand_path(&s);
            }
            "scrcpy_version" => {
                let s = parse_string(value, n)?;
                if s.trim().is_empty() {
                    return Err(format!("line {n}: scrcpy_version must not be empty"));
                }
                self.android.scrcpy_version = s;
            }
            "max_edge" => {
                let v = parse_u64(value, n)?;
                if v == 0 || v > 8192 {
                    return Err(format!("line {n}: max_edge must be 1..=8192"));
                }
                self.android.max_edge = v as u32;
            }
            "jpeg_quality" => {
                let v = parse_u64(value, n)?;
                if !(1..=100).contains(&v) {
                    return Err(format!("line {n}: jpeg_quality must be 1..=100"));
                }
                self.android.jpeg_quality = v as u8;
            }
            "gone_after_s" => {
                let v = parse_u64(value, n)?;
                if v == 0 {
                    return Err(format!("line {n}: gone_after_s must be at least 1"));
                }
                self.android.gone_after_s = v;
            }
            other => return Err(format!("line {n}: unknown key `{other}` in [android]")),
        }
        Ok(())
    }

    fn finish(self) -> Result<Config, String> {
        if self.devices.is_empty() {
            return Err("no [device.NAME] sections in config".into());
        }
        if let Some(brain) = self.android.brain.trim().strip_prefix("ws://").or_else(|| self.android.brain.trim().strip_prefix("wss://")) {
            if brain.is_empty() {
                return Err("android.brain must be a ws:// URL".into());
            }
        } else {
            return Err("android.brain must be a ws:// or wss:// URL".into());
        }
        let mut devices = BTreeMap::new();
        let mut serials: BTreeMap<String, String> = BTreeMap::new();
        let shared_max_edge = self.android.max_edge;
        let shared_jpeg_quality = self.android.jpeg_quality;
        let shared_gone_after_s = self.android.gone_after_s;
        let shared_scrcpy_server = self.android.scrcpy_server.clone();
        let shared_scrcpy_version = self.android.scrcpy_version.clone();
        for (name, mut b) in self.devices {
            b.cfg.max_edge = shared_max_edge;
            b.cfg.jpeg_quality = shared_jpeg_quality;
            b.cfg.gone_after_s = shared_gone_after_s;
            b.cfg.scrcpy_server = shared_scrcpy_server.clone();
            b.cfg.scrcpy_version = shared_scrcpy_version.clone();
            if !b.serial_set || b.cfg.serial.trim().is_empty() {
                return Err(format!("device {name}: missing serial"));
            }
            if !b.screen_set || b.cfg.screen.trim().is_empty() {
                return Err(format!("device {name}: missing screen"));
            }
            if b.cfg.mode == Mode::Drive && b.cfg.policy == Policy::Observe {
                return Err(format!(
                    "device {name}: mode = \"drive\" with policy = \"observe\" is refused"
                ));
            }
            if let Some(other) = serials.insert(b.cfg.serial.clone(), name.clone()) {
                return Err(format!(
                    "devices {other} and {name} share serial {}",
                    b.cfg.serial
                ));
            }
            b.cfg.token_file = b
                .token_file
                .unwrap_or_else(|| default_token_file(&name));
            devices.insert(name, b.cfg);
        }
        Ok(Config { android: self.android, devices })
    }
}

fn device_key(dev: &mut DeviceBuilder, key: &str, value: &str, n: usize) -> Result<(), String> {
    match key {
        "serial" => {
            let s = parse_string(value, n)?;
            if s.trim().is_empty() {
                return Err(format!("line {n}: serial must not be empty"));
            }
            dev.cfg.serial = s;
            dev.serial_set = true;
        }
        "screen" => {
            let s = parse_string(value, n)?;
            if s.trim().is_empty() {
                return Err(format!("line {n}: screen must not be empty"));
            }
            dev.cfg.screen = s;
            dev.screen_set = true;
        }
        "mode" => {
            let s = parse_string(value, n)?;
            dev.cfg.mode = match Mode::parse(&s) {
                Some(Mode::Background) => {
                    return Err(format!("line {n}: mode must be dry-run or drive"));
                }
                Some(m) => m,
                None => return Err(format!("line {n}: mode must be dry-run or drive")),
            };
        }
        "policy" => {
            let s = parse_string(value, n)?;
            dev.cfg.policy = Policy::parse(&s)
                .ok_or_else(|| format!("line {n}: policy must be playground, harmless, nav-only or observe"))?;
        }
        "token_file" => {
            let s = parse_string(value, n)?;
            if s.trim().is_empty() {
                return Err(format!("line {n}: token_file must not be empty"));
            }
            dev.token_file = Some(expand_path(&s));
        }
        "reconnect_hook" => {
            dev.cfg.reconnect_hook = parse_string(value, n)?;
        }
        "compose_guard_px" => {
            let v = parse_u64(value, n)?;
            if v > i32::MAX as u64 {
                return Err(format!("line {n}: compose_guard_px is too large"));
            }
            dev.cfg.compose_guard_px = v as i32;
        }
        "extra_compose_packages" => {
            dev.cfg.extra_compose_packages = parse_array(value, n)?;
        }
        "extra_deny_labels" => {
            dev.cfg.extra_deny_labels = parse_array(value, n)?;
        }
        "open_allow" => {
            dev.cfg.open_allow = parse_array(value, n)?;
        }
        "enabled" => {
            dev.cfg.enabled = parse_bool(value, n)?;
        }
        other => return Err(format!("line {n}: unknown key `{other}` in device section")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_expand_a_leading_tilde() {
        let home = Some(std::ffi::OsString::from("/home/dnd"));
        assert_eq!(expand_path_with("~/x/y", home.clone()), PathBuf::from("/home/dnd/x/y"));
        assert_eq!(expand_path_with("~", home), PathBuf::from("/home/dnd"));
        assert_eq!(expand_path_with("/abs", Some("/home/dnd".into())), PathBuf::from("/abs"));
        assert_eq!(expand_path_with("~user/x", None), PathBuf::from("~user/x"));
    }

    #[test]
    fn policy_and_mode_names_round_trip() {
        for p in [Policy::Playground, Policy::Harmless, Policy::NavOnly, Policy::Observe] {
            assert_eq!(Policy::parse(p.as_str()), Some(p));
        }
        assert_eq!(Policy::parse("other"), None);
    }
}
