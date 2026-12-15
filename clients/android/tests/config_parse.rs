//! `android.toml` parser, validation and selection tests (no devices needed).

use std::path::{Path, PathBuf};

use freefall_android::config::{Config, Policy, expand_path};
use freefall_client_core::protocol::Mode;

const SAMPLE: &str = r#"
# fleet android devices
[android]
brain = "ws://127.0.0.1:8765/v1/session"
adb = "/usr/bin/adb"
scrcpy_server = "/usr/share/scrcpy/scrcpy-server"
scrcpy_version = "5.1"          # must equal the server jar's version exactly
max_edge = 1568                 # JPEG long edge, as on Linux
jpeg_quality = 80
gone_after_s = 60               # adb offline this long -> capture_ended

[device.oppo]
serial = "100.95.129.85:5555"
screen = "phone"
mode = "drive"
policy = "playground"
token_file = "/tmp/fleet-token-oppo"
reconnect_hook = ""
compose_guard_px = 300
extra_compose_packages = ["com.example.chat", "com.example.mail"]
extra_deny_labels = ["delete forever"]
open_allow = []

[device.tab]
serial = "100.68.242.35:5555"
screen = "tablet"
mode = "drive"
policy = "harmless"
open_allow = ["com.android.settings", "com.android.calculator2", "com.android.deskclock"]
token_file = "/tmp/fleet-token-tab"

[device.mediabox]
serial = "100.118.43.71:5555"
screen = "tv"
mode = "dry-run"
policy = "observe"
token_file = "/tmp/fleet-token-mediabox"
enabled = true
"#;

#[test]
fn the_design_sample_config_parses_with_all_fields() {
    let c = Config::parse(SAMPLE).unwrap();
    assert_eq!(c.android.brain, "ws://127.0.0.1:8765/v1/session");
    assert_eq!(c.android.adb, PathBuf::from("/usr/bin/adb"));
    assert_eq!(c.android.scrcpy_server, PathBuf::from("/usr/share/scrcpy/scrcpy-server"));
    assert_eq!(c.android.scrcpy_version, "5.1");
    assert_eq!(c.android.max_edge, 1568);
    assert_eq!(c.android.jpeg_quality, 80);
    assert_eq!(c.android.gone_after_s, 60);

    let names: Vec<&str> = c.devices.keys().map(String::as_str).collect();
    assert_eq!(names, ["mediabox", "oppo", "tab"]);

    let oppo = &c.devices["oppo"];
    assert_eq!(oppo.serial, "100.95.129.85:5555");
    assert_eq!(oppo.screen, "phone");
    assert_eq!(oppo.mode, Mode::Drive);
    assert_eq!(oppo.policy, Policy::Playground);
    assert_eq!(oppo.token_file, PathBuf::from("/tmp/fleet-token-oppo"));
    assert_eq!(oppo.reconnect_hook, "");
    assert_eq!(oppo.compose_guard_px, 300);
    assert_eq!(oppo.extra_compose_packages, ["com.example.chat", "com.example.mail"]);
    assert_eq!(oppo.extra_deny_labels, ["delete forever"]);
    assert!(oppo.open_allow.is_empty());
    assert!(oppo.enabled);

    let tab = &c.devices["tab"];
    assert_eq!(tab.mode, Mode::Drive);
    assert_eq!(tab.policy, Policy::Harmless);
    assert_eq!(tab.open_allow.len(), 3);

    let mediabox = &c.devices["mediabox"];
    assert_eq!(mediabox.mode, Mode::DryRun);
    assert_eq!(mediabox.policy, Policy::Observe);
}

#[test]
fn defaults_fill_in_when_the_android_section_is_absent() {
    let c = Config::parse(
        r#"
[device.only]
serial = "s"
screen = "phone"
"#,
    )
    .unwrap();
    assert_eq!(c.android.max_edge, 1568);
    assert_eq!(c.android.jpeg_quality, 80);
    assert_eq!(c.android.gone_after_s, 60);
    assert_eq!(c.android.scrcpy_version, "5.1");
    assert_eq!(c.android.brain, "ws://127.0.0.1:8765/v1/session");
    let d = &c.devices["only"];
    assert_eq!(d.mode, Mode::DryRun);
    assert_eq!(d.policy, Policy::Observe);
    assert_eq!(d.compose_guard_px, 300);
    assert!(d.enabled);
    assert!(d.token_file.ends_with("fleet-token-only"));
}

#[test]
fn comments_inside_strings_and_escapes_are_preserved() {
    let c = Config::parse(
        r##"
[device.oppo]
serial = "ser#ial"  # trailing comment
screen = "ph\"one"
reconnect_hook = "echo \"# not a comment\"" # real comment
extra_deny_labels = ["a # b", "c\"d"]
"##,
    )
    .unwrap();
    let d = &c.devices["oppo"];
    assert_eq!(d.serial, "ser#ial");
    assert_eq!(d.screen, "ph\"one");
    assert_eq!(d.reconnect_hook, "echo \"# not a comment\"");
    assert_eq!(d.extra_deny_labels, ["a # b", "c\"d"]);
}

#[test]
fn tilde_paths_expand_for_adb_scrcpy_and_tokens() {
    let home = std::env::var_os("HOME");
    let c = Config::parse(
        r#"
[android]
adb = "~/bin/adb"
scrcpy_server = "~/.local/share/scrcpy-server"
[device.oppo]
serial = "s"
screen = "phone"
token_file = "~/tokens/oppo"
"#,
    )
    .unwrap();
    assert_eq!(c.android.adb, expand_path("~/bin/adb"));
    assert_eq!(c.android.scrcpy_server, expand_path("~/.local/share/scrcpy-server"));
    assert_eq!(c.devices["oppo"].token_file, expand_path("~/tokens/oppo"));
    if let Some(h) = home {
        assert_eq!(c.devices["oppo"].token_file, PathBuf::from(h).join("tokens/oppo"));
    }
}

#[test]
fn invalid_names_sections_and_syntax_name_the_line() {
    let err = Config::parse(
        r#"
[device.Oppo]
serial = "s"
screen = "phone"
"#,
    )
    .unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    assert!(err.contains("invalid device name"), "{err}");

    for bad in [
        "[device.bad_name]\nserial = \"s\"\nscreen = \"phone\"\n",
        "[device.-bad]\nserial = \"s\"\nscreen = \"phone\"\n",
        "[device.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa]\nserial = \"s\"\nscreen = \"phone\"\n",
    ] {
        assert!(Config::parse(bad).unwrap_err().contains("invalid device name"));
    }

    let err = Config::parse("[android]\nunknown = 1\n[device.a]\nserial=\"s\"\nscreen=\"x\"\n").unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    assert!(err.contains("unknown key"), "{err}");

    let err = Config::parse("[device.a]\nserial = nope\n").unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    assert!(err.contains("quoted string"), "{err}");

    let err = Config::parse("top = \"x\"\n").unwrap_err();
    assert!(err.contains("line 1"), "{err}");
    assert!(err.contains("outside a section"), "{err}");

    let err = Config::parse("[other]\nx = 1\n").unwrap_err();
    assert!(err.contains("line 1"), "{err}");
    assert!(err.contains("unknown section"), "{err}");

    let err = Config::parse("[device.a]\nserial=\"s\"\nserial=\"t\"\n").unwrap_err();
    assert!(err.contains("line 3"), "{err}");
    assert!(err.contains("duplicate key"), "{err}");

    let err = Config::parse("[device.a]\nserial=\"s\"\n[device.a]\nserial=\"t\"\n").unwrap_err();
    assert!(err.contains("line 3"), "{err}");
    assert!(err.contains("duplicate"), "{err}");
}

#[test]
fn scalar_and_array_values_are_validated() {
    let base = "[device.a]\nserial = \"s\"\nscreen = \"x\"\n";
    for (line, needle) in [
        ("mode = \"background\"", "dry-run or drive"),
        ("mode = \"other\"", "dry-run or drive"),
        ("policy = \"all\"", "playground, harmless, nav-only or observe"),
        ("enabled = yes", "true or false"),
        ("compose_guard_px = -1", "non-negative integer"),
        ("open_allow = [\"a\", 2]", "quoted string"),
        ("open_allow = \"a\"", "array of strings"),
        ("token_file = \"\"", "token_file must not be empty"),
    ] {
        let text = format!("{base}{line}\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("line 4"), "for {line}: {err}");
        if !needle.is_empty() {
            assert!(err.contains(needle), "for {line}: {err}");
        }
    }

    for (line, needle) in [
        ("serial = \"\"", "serial must not be empty"),
        ("screen = \"\"", "screen must not be empty"),
    ] {
        let text = format!("[device.a]\n{line}\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("line 2"), "for {line}: {err}");
        assert!(err.contains(needle), "for {line}: {err}");
    }

    for line in [
        "max_edge = 0",
        "max_edge = 9000",
        "jpeg_quality = 0",
        "jpeg_quality = 101",
        "gone_after_s = 0",
        "adb = \"\"",
        "scrcpy_server = \"\"",
        "scrcpy_version = \"\"",
    ] {
        let text = format!("[android]\n{line}\n{base}");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("line 2"), "for {line}: {err}");
    }

    let err = Config::parse(&format!("[android]\nbrain = \"http://127.0.0.1:8765\"\n{base}")).unwrap_err();
    assert!(err.contains("ws://"), "{err}");
    let err = Config::parse(&format!("[android]\nbrain = \"\"\n{base}")).unwrap_err();
    assert!(err.contains("brain must not be empty"), "{err}");

    let c = Config::parse(&format!(
        "[android]\nmax_edge = 1920\njpeg_quality = 90\ngone_after_s = 5\n{base}open_allow = [\"a\", \"b\",]\n"
    ))
    .unwrap();
    assert_eq!(c.android.max_edge, 1920);
    assert_eq!(c.android.jpeg_quality, 90);
    assert_eq!(c.android.gone_after_s, 5);
    assert_eq!(c.devices["a"].open_allow, ["a", "b"]);
    // The shared [android] capture/scrcpy settings are copied onto each device
    // config so the per-device backends see them on dev.cfg.
    let d = &c.devices["a"];
    assert_eq!(d.max_edge, 1920);
    assert_eq!(d.jpeg_quality, 90);
    assert_eq!(d.gone_after_s, 5);
    assert_eq!(d.scrcpy_server, PathBuf::from("/usr/share/scrcpy/scrcpy-server"));
    assert_eq!(d.scrcpy_version, "5.1");
}

#[test]
fn cross_device_validation_rejects_duplicates_and_drive_observe() {
    let err = Config::parse(
        r#"
[device.a]
serial = "same"
screen = "phone"
[device.b]
serial = "same"
screen = "tv"
"#,
    )
    .unwrap_err();
    assert!(err.contains("a"), "{err}");
    assert!(err.contains("b"), "{err}");
    assert!(err.contains("same"), "{err}");

    let err = Config::parse(
        r#"
[device.a]
serial = "s"
screen = "phone"
mode = "drive"
policy = "observe"
"#,
    )
    .unwrap_err();
    assert!(err.contains("refused"), "{err}");

    let err = Config::parse("[device.a]\nserial = \"s\"\n").unwrap_err();
    assert!(err.contains("missing screen"), "{err}");
    let err = Config::parse("[device.a]\nscreen = \"phone\"\n").unwrap_err();
    assert!(err.contains("missing serial"), "{err}");
    let err = Config::parse("[android]\nbrain = \"ws://127.0.0.1:8765\"\n").unwrap_err();
    assert!(err.contains("no [device.NAME]"), "{err}");
}

#[test]
fn enabled_devices_only_and_only_selection_rules() {
    let c = Config::parse(
        r#"
[device.alpha]
serial = "a"
screen = "phone"
[device.beta]
serial = "b"
screen = "tablet"
enabled = false
[device.gamma]
serial = "c"
screen = "tv"
"#,
    )
    .unwrap();
    let all = c.enabled_devices();
    let names: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
    assert_eq!(names, ["alpha", "gamma"]);

    let only = c
        .select(Some(&["gamma".to_string(), "alpha".to_string(), "gamma".to_string()]))
        .unwrap();
    assert_eq!(only.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["gamma", "alpha"]);

    let err = c.select(Some(&["nope".to_string()])).unwrap_err();
    assert!(err.contains("no such device"), "{err}");
    let err = c.select(Some(&["beta".to_string()])).unwrap_err();
    assert!(err.contains("disabled"), "{err}");

    let disabled_all = Config::parse(
        "[device.a]\nserial=\"a\"\nscreen=\"phone\"\nenabled = false\n",
    )
    .unwrap();
    let err = disabled_all.select(None).unwrap_err();
    assert!(err.contains("no enabled devices"), "{err}");
}

#[cfg(unix)]
#[test]
fn load_requires_a_private_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("freefall-android-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("android.toml");
    std::fs::write(&path, "[device.a]\nserial=\"s\"\nscreen=\"phone\"\n").unwrap();

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = Config::load(&path).unwrap_err();
    assert!(err.contains("private") || err.contains("600"), "{err}");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let c = Config::load(&path).unwrap();
    assert_eq!(c.devices["a"].serial, "s");

    let err = Config::load(Path::new("/nonexistent/android.toml")).unwrap_err();
    assert!(err.contains("android config"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}
