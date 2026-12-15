//! `open "App"`: exact package, English aliases, the scrcpy list_apps label
//! cache, then resolve-activity and `am start`.

use std::time::Duration;

use crate::device::Device;
use crate::input::shell_quote;
use crate::safety::{self, front_package, Action};
use crate::scrcpy;

struct Alias {
    names: &'static [&'static str],
    packages: &'static [&'static str],
}

const ALIASES: &[Alias] = &[
    Alias { names: &["settings", "ayarlar"], packages: &["com.android.settings"] },
    Alias {
        names: &["calculator", "hesap makinesi"],
        packages: &[
            "com.google.android.calculator",
            "com.android.calculator2",
            "com.coloros.calculator",
            "com.oppo.calculator",
            "com.sec.android.app.popupcalculator",
        ],
    },
    Alias {
        names: &["clock", "saat"],
        packages: &["com.google.android.deskclock", "com.android.deskclock", "com.coloros.alarmclock"],
    },
    Alias { names: &["notes", "notlar"], packages: &["com.coloros.note", "com.google.android.keep"] },
    Alias {
        names: &["files", "dosyalar"],
        packages: &["com.google.android.documentsui", "com.android.documentsui", "com.coloros.filemanager"],
    },
    Alias { names: &["browser", "chrome", "tarayıcı"], packages: &["com.android.chrome", "org.lineageos.jelly"] },
    Alias {
        names: &["camera", "kamera"],
        packages: &[
            "com.android.camera2",
            "com.android.camera",
            "com.oppo.camera",
            "org.lineageos.aperture",
            "org.lineageos.snap",
            "com.sec.android.app.camera",
        ],
    },
    Alias {
        names: &["gallery", "galeri"],
        packages: &["com.google.android.apps.photos", "com.coloros.gallery3d", "com.android.gallery3d"],
    },
    Alias {
        names: &["youtube"],
        packages: &["com.google.android.youtube", "com.google.android.youtube.tv"],
    },
    Alias {
        names: &["smarttube"],
        packages: &[
            "org.smarttube.stable",
            "com.teamsmart.videomanager.tv",
            "com.liskovsoft.smarttubetv.beta",
        ],
    },
    Alias {
        names: &["play store", "playstore", "play_store"],
        packages: &["com.android.vending"],
    },
];

/// Candidate packages for an English app name.
pub fn alias_candidates(name: &str) -> Option<&'static [&'static str]> {
    let want = safety::fold_text(name);
    ALIASES.iter().find(|a| a.names.iter().any(|n| safety::fold_text(n) == want)).map(|a| a.packages)
}

fn valid_package(pkg: &str) -> bool {
    pkg.contains('.')
        && !pkg.starts_with('.')
        && !pkg.ends_with('.')
        && pkg.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

fn package_installed(dev: &Device, pkg: &str) -> Result<bool, String> {
    if !valid_package(pkg) {
        return Ok(false);
    }
    match dev.adb.shell(&format!("pm path {pkg}"), Duration::from_secs(5)) {
        Ok(out) => Ok(out.lines().any(|l| l.trim().starts_with("package:"))),
        Err(e) if e.starts_with(crate::adb::ADB_OFFLINE) => Err(e),
        Err(_) => Ok(false),
    }
}

/// Match a query against `(label, package)` pairs: equal first, then
/// starts-with, then core's loose `same_app` rule.
pub fn match_labels(apps: &[(String, String)], query: &str) -> Result<String, String> {
    let q = safety::fold_text(query);
    if q.is_empty() {
        return Err("app_not_found".into());
    }
    let folded: Vec<(String, String, String)> = apps
        .iter()
        .map(|(label, pkg)| (safety::fold_text(label), label.clone(), pkg.clone()))
        .collect();

    let stages: [&dyn Fn(&str) -> bool; 3] = [
        &|label: &str| label == q,
        &|label: &str| label.starts_with(&q),
        &|label: &str| freefall_client_core::session::same_app(&q, label),
    ];
    for matcher in stages {
        let mut hits: Vec<(String, String)> = Vec::new();
        for (label_fold, label, pkg) in &folded {
            if matcher(label_fold) && !hits.iter().any(|(_, p)| p == pkg) {
                hits.push((label.clone(), pkg.clone()));
            }
        }
        if hits.len() == 1 {
            return Ok(hits[0].1.clone());
        }
        if hits.len() > 1 {
            let names: Vec<String> = hits.into_iter().map(|(l, _)| l).collect();
            return Err(format!("ambiguous_app: {}", names.join(", ")));
        }
    }
    // Also allow a direct package-shaped query to match a listed package.
    if valid_package(query) {
        for (_, _, pkg) in &folded {
            if pkg == query {
                return Ok(pkg.clone());
            }
        }
    }
    Err("app_not_found".into())
}

/// Last component line of `cmd package resolve-activity --brief`: `pkg/act`.
pub fn parse_component(output: &str) -> Option<String> {
    for line in output.lines().rev() {
        for tok in line.split_whitespace() {
            let Some((pkg, act)) = tok.split_once('/') else { continue };
            if !valid_package(pkg) || act.is_empty() {
                continue;
            }
            if act.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$')) {
                return Some(format!("{pkg}/{act}"));
            }
        }
    }
    None
}

/// Resolve a launchable app: returns its package and, for steps 1-2, the
/// component already resolved while checking that the candidate has a
/// launcher activity.
fn resolve_package(dev: &Device, name: &str) -> Result<(String, Option<String>), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("app_not_found".into());
    }
    // 1. exact package name, only when it has a launchable activity
    if valid_package(name)
        && package_installed(dev, name)?
        && let Some(component) = resolve_activity_component(dev, name)?
    {
        return Ok((name.to_string(), Some(component)));
    }
    // 2. English aliases: first installed candidate with a launchable activity wins
    if let Some(candidates) = alias_candidates(name) {
        for pkg in candidates {
            if package_installed(dev, pkg)?
                && let Some(component) = resolve_activity_component(dev, pkg)?
            {
                return Ok(((*pkg).to_string(), Some(component)));
            }
        }
    }
    // 3. scrcpy list_apps label cache
    let apps = scrcpy::list_apps(dev)?;
    let pkg = match_labels(&apps, name)?;
    Ok((pkg, None))
}

fn resolve_activity_component(dev: &Device, pkg: &str) -> Result<Option<String>, String> {
    let cmd = format!(
        "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {pkg}"
    );
    let out = dev.adb.shell(&cmd, Duration::from_secs(10)).map_err(|e| format!("resolve_activity_failed: {e}"))?;
    Ok(parse_component(&out))
}

fn resolve_activity(dev: &Device, pkg: &str) -> Result<String, String> {
    resolve_activity_component(dev, pkg)?.ok_or_else(|| format!("resolve_activity_failed: {pkg}"))
}

/// Resolve and launch an app on the thread-local current device.
pub fn open_app(name: &str) -> Result<&'static str, String> {
    let dev = crate::device::current().ok_or_else(|| "no_current_device".to_string())?;
    safety::check_open_allowed_up_front(&dev)?;
    let (pkg, resolved_component) = resolve_package(&dev, name)?;
    safety::check(&dev, &Action::Open { package: &pkg })?;
    if let Some(focus) = dev.adb.focus()?
        && front_package(&focus) == Some(pkg.as_str())
    {
        return Ok("noop");
    }
    let component = match resolved_component {
        Some(component) => component,
        None => resolve_activity(&dev, &pkg)?,
    };
    let safe_component = if component
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/'))
    {
        component
    } else {
        shell_quote(&component)
    };
    let cmd = format!(
        "am start -n {safe_component} -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000"
    );
    let out = dev
        .adb
        .shell(&cmd, Duration::from_secs(10))
        .map_err(|e| format!("am_start_failed: {e}"))?;
    let low = out.to_ascii_lowercase();
    if low.contains("error:") || low.contains("exception") || low.contains("unable to resolve intent") {
        let msg = out.lines().last().unwrap_or("").trim();
        return Err(format!("am_start_failed: {msg}"));
    }
    Ok("am-start")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_covers_the_design_names() {
        assert_eq!(alias_candidates("Settings"), Some(&["com.android.settings"][..]));
        assert_eq!(alias_candidates("calculator").unwrap()[0], "com.google.android.calculator");
        assert!(alias_candidates("calculator").unwrap().contains(&"com.android.calculator2"));
        assert_eq!(alias_candidates("clock").unwrap()[0], "com.google.android.deskclock");
        assert_eq!(alias_candidates("notes").unwrap()[0], "com.coloros.note");
        assert_eq!(alias_candidates("files").unwrap()[0], "com.google.android.documentsui");
        assert_eq!(alias_candidates("browser"), alias_candidates("chrome"));
        assert_eq!(alias_candidates("browser").unwrap(), &["com.android.chrome", "org.lineageos.jelly"]);
        assert_eq!(alias_candidates("play store"), Some(&["com.android.vending"][..]));
        assert_eq!(
            alias_candidates("camera").unwrap(),
            &[
                "com.android.camera2",
                "com.android.camera",
                "com.oppo.camera",
                "org.lineageos.aperture",
                "org.lineageos.snap",
                "com.sec.android.app.camera",
            ]
        );
        assert_eq!(
            alias_candidates("gallery").unwrap(),
            &["com.google.android.apps.photos", "com.coloros.gallery3d", "com.android.gallery3d"]
        );
        assert_eq!(
            alias_candidates("youtube").unwrap(),
            &["com.google.android.youtube", "com.google.android.youtube.tv"]
        );
        assert_eq!(
            alias_candidates("smarttube").unwrap(),
            &["org.smarttube.stable", "com.teamsmart.videomanager.tv", "com.liskovsoft.smarttubetv.beta"]
        );
        for name in ["camera", "gallery", "youtube", "smarttube"] {
            assert!(!alias_candidates(name).unwrap().contains(&"com.android.vending"), "{name}");
        }
        assert_eq!(alias_candidates("nope"), None);
    }

    #[test]
    fn turkish_aliases_resolve_to_the_same_candidates_without_the_label_cache() {
        for (tr, en) in [
            ("ayarlar", "settings"),
            ("hesap makinesi", "calculator"),
            ("saat", "clock"),
            ("notlar", "notes"),
            ("dosyalar", "files"),
            ("kamera", "camera"),
            ("galeri", "gallery"),
            ("tarayıcı", "browser"),
        ] {
            assert_eq!(alias_candidates(tr), alias_candidates(en), "{tr} -> {en}");
        }
        let dev = fake_device_for_resolution(
            "launch-turkish-alias",
            "",
            |pkg| (pkg == "com.android.settings").then_some("com.android.settings/.Settings"),
        );
        let (pkg, component) = resolve_package(&dev, "Ayarlar").unwrap();
        assert_eq!(pkg, "com.android.settings");
        assert_eq!(component.as_deref(), Some("com.android.settings/.Settings"));
    }

    #[test]
    fn matches_labels_equal_then_starts_then_loose_and_reports_ambiguity() {
        let apps = vec![
            ("Ayarlar".to_string(), "com.android.settings".to_string()),
            ("Hesap Makinesi".to_string(), "com.android.calculator2".to_string()),
            ("Saat".to_string(), "com.android.deskclock".to_string()),
            ("Kamera Deliği".to_string(), "eu.hxreborn.phdp".to_string()),
        ];
        assert_eq!(match_labels(&apps, "ayarlar").unwrap(), "com.android.settings");
        assert_eq!(match_labels(&apps, "AYARLAR").unwrap(), "com.android.settings");
        assert_eq!(match_labels(&apps, "hesap makinesi").unwrap(), "com.android.calculator2");
        assert_eq!(match_labels(&apps, "hesap").unwrap(), "com.android.calculator2");
        assert_eq!(match_labels(&apps, "saat").unwrap(), "com.android.deskclock");
        assert_eq!(match_labels(&apps, "kamera deligi").unwrap(), "eu.hxreborn.phdp");
        assert_eq!(match_labels(&apps, "unknown"), Err("app_not_found".into()));
        let ambiguous = vec![
            ("Calculator".to_string(), "a.b".to_string()),
            ("Calc Plus".to_string(), "c.d".to_string()),
        ];
        assert_eq!(match_labels(&ambiguous, "calc"), Err("ambiguous_app: Calculator, Calc Plus".into()));
    }

    #[test]
    fn parses_resolve_activity_component() {
        let out = "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=true\ncom.android.settings/.Settings\n";
        assert_eq!(parse_component(out).as_deref(), Some("com.android.settings/.Settings"));
        assert_eq!(parse_component("No activity found"), None);
    }

    fn fake_device_for_resolution(
        serial: &str,
        apps: &str,
        resolve: impl Fn(&str) -> Option<&'static str> + Send + Sync + 'static,
    ) -> Device {
        use std::sync::{Arc, Mutex};
        use crate::adb::{Adb, AdbRunner};
        use crate::config::{DeviceConfig, Policy};
        use crate::device::Shared;
        use freefall_client_core::privacy::TargetBinding;

        type Resolver = Box<dyn Fn(&str) -> Option<&'static str> + Send + Sync>;

        struct Fake {
            apps: String,
            resolve: Resolver,
        }
        impl AdbRunner for Fake {
            fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
                let cmd = args.get(3).map(String::as_str).unwrap_or("");
                if args.get(2).map(String::as_str) == Some("shell") {
                    if let Some(pkg) = cmd.strip_prefix("pm path ") {
                        return Ok(format!("package:/data/app/{pkg}.apk\n").into_bytes());
                    }
                    if let Some(pkg) = cmd.rsplit(' ').next()
                        && cmd.starts_with("cmd package resolve-activity")
                    {
                        return Ok(match (self.resolve)(pkg) {
                            Some(c) => format!("{c}\n").into_bytes(),
                            None => b"No activity found\n".to_vec(),
                        });
                    }
                    if cmd.contains("list_apps=true") {
                        return Ok(self.apps.clone().into_bytes());
                    }
                    if cmd == "dumpsys window" {
                        return Ok(b"  mCurrentFocus=Window{a u0 com.android.launcher3/.Launcher}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n".to_vec());
                    }
                }
                if args.get(2).map(String::as_str) == Some("push") {
                    return Ok(Vec::new());
                }
                Ok(Vec::new())
            }
        }
        let cfg = DeviceConfig {
            serial: serial.into(),
            policy: Policy::Playground,
            scrcpy_server: "/usr/share/scrcpy/scrcpy-server".into(),
            scrcpy_version: "5.1".into(),
            ..DeviceConfig::default()
        };
        Device {
            name: "test".into(),
            cfg,
            adb: Adb::with_runner(
                serial,
                Arc::new(Fake { apps: apps.to_string(), resolve: Box::new(resolve) }),
            ),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared {
                size: (640, 800),
                focus: Some("com.android.launcher3/.Launcher".into()),
                ..Shared::default()
            }),
            boot_id: "boot".into(),
        }
    }

    #[test]
    fn skips_installed_candidates_without_a_launchable_activity() {
        let dev = fake_device_for_resolution(
            "launch-no-activity-alias",
            "* Settings com.android.settings\n",
            |pkg| match pkg {
                "com.android.calculator2" => Some("com.android.calculator2/.Calculator"),
                _ => None,
            },
        );
        let (pkg, component) = resolve_package(&dev, "calculator").unwrap();
        assert_eq!(pkg, "com.android.calculator2");
        assert_eq!(component.as_deref(), Some("com.android.calculator2/.Calculator"));

        let dev = fake_device_for_resolution(
            "launch-no-activity-any",
            "* Settings com.android.settings\n",
            |_| None,
        );
        assert_eq!(resolve_package(&dev, "com.android.calculator2"), Err("app_not_found".into()));
        assert_eq!(resolve_package(&dev, "calculator"), Err("app_not_found".into()));
    }

    #[test]
    fn falls_through_to_the_label_cache_when_installed_candidates_are_not_launchable() {
        let dev = fake_device_for_resolution(
            "launch-no-activity-label",
            "* Hesap Makinesi com.example.calc\n",
            |pkg| (pkg == "com.example.calc").then_some("com.example.calc/.Main"),
        );
        let (pkg, component) = resolve_package(&dev, "hesap makinesi").unwrap();
        assert_eq!(pkg, "com.example.calc");
        assert_eq!(component, None);
    }
}
